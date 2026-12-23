//! Interactive pod exec over the Kubernetes WebSocket channel protocol.
//!
//! `kubectl exec -it` is not a command runner: it opens a remote pseudo
//! terminal and multiplexes several byte streams over one connection. The
//! Kubernetes protocol assigns each stream a channel byte in front of every
//! binary frame:
//!
//! | channel | direction | payload |
//! |---|---|---|
//! | 0 | client → server | stdin |
//! | 1 | server → client | stdout |
//! | 2 | server → client | stderr |
//! | 3 | server → client | a JSON `Status` object (exit code, failure reason) |
//! | 4 | client → server | `{"Width":80,"Height":24}` resize |
//!
//! Speaking it directly is what makes a real terminal possible: the remote
//! process sees a pty, so `vim`, `top` and `less` work, and window-size changes
//! reach the program. Delegating to `kubectl` could never do this, because its
//! stdio is a pipe on this side and a pty only on the other.
//!
//! TLS is not re-implemented here: the client's `rustls` configuration (cluster
//! CA plus client certificate, or the public roots) is handed to a raw
//! `TcpStream`, and the WebSocket handshake runs over that stream. The
//! connection lives on its own thread; the UI talks to it through two channels,
//! one command queue in and one event queue out, so a blocked socket can never
//! stall the window.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use tungstenite::client::{ClientRequestBuilder, IntoClientRequest};
use tungstenite::Message;

use crate::client::{ClientError, KubeClient};
use crate::spdy::{self, Frame, SpdyCodec};

/// The multiplexing protocol every supported Kubernetes version understands.
pub const PROTOCOL: &str = "v4.channel.k8s.io";

const STDIN: u8 = 0;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const STATUS: u8 = 3;
const RESIZE: u8 = 4;
/// v5 servers may send this to close the session deliberately.
const CLOSE_SIGNAL: u8 = 255;

/// How long a read may block before the writer gets a turn. Short enough that
/// typing feels immediate, long enough not to spin a core.
const READ_POLL: Duration = Duration::from_millis(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the UI sends to the terminal thread.
#[derive(Debug)]
pub enum TerminalInput {
    Stdin(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Close,
}

/// What the terminal thread reports back.
#[derive(Debug, Clone)]
pub enum TerminalEvent {
    /// Bytes for the local emulator: stdout and stderr are interleaved in the
    /// order the server sent them, exactly as a real terminal sees them.
    Output(Vec<u8>),
    /// A status object arrived; the string is the human-readable reason, and a
    /// closed session keeps the last one so the pane can show why it ended.
    Status(String),
    /// The socket is gone. Sent exactly once, after any status.
    Closed,
}

/// A live interactive session. Dropping it closes the socket and joins the
/// reader thread, so closing the pane leaves no thread, socket or child behind.
pub struct TerminalSession {
    input: Sender<TerminalInput>,
    output: Receiver<TerminalEvent>,
    thread: Option<JoinHandle<()>>,
    transport: &'static str,
}

impl TerminalSession {
    /// Which wire protocol carried this session: `websocket` or `spdy`.
    pub fn transport(&self) -> &'static str {
        self.transport
    }

    pub fn send(&self, input: TerminalInput) {
        // A closed session is not an error the caller can act on: the event
        // queue already carries the reason.
        let _ = self.input.send(input);
    }

    /// Non-blocking drain. The UI calls this once per frame.
    pub fn drain(&self) -> Vec<TerminalEvent> {
        self.output.try_iter().collect()
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.input.send(TerminalInput::Close);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl KubeClient {
    /// Open a pty-backed shell in a pod. Blocks for the TCP/TLS and
    /// WebSocket (or SPDY) handshake, so callers run it on a worker; the
    /// returned session is already connected and its reader thread is running.
    ///
    /// WebSocket streaming is tried first. API servers before Kubernetes 1.30
    /// (and some proxies that strip `Upgrade`) only speak SPDY, so a refused
    /// WebSocket handshake falls back to a minimal SPDY/3.1 client.
    pub fn open_terminal(
        &self,
        namespace: &str,
        pod: &str,
        container: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalSession, ClientError> {
        let target = exec_target(self.base(), namespace, pod, container)?;
        let stream = self.connect_stream(&target.ws_url)?;
        match self.open_websocket_session(stream, &target.ws_url, cols, rows) {
            Ok(session) => Ok(session),
            Err(websocket_error) => {
                let stream = self.connect_stream(&target.ws_url)?;
                match self.open_spdy_session(stream, &target, cols, rows) {
                    Ok(session) => Ok(session),
                    Err(spdy_error) => Err(ClientError::Transport(format!(
                        "WebSocket exec failed: {websocket_error}; SPDY fallback failed: {spdy_error}"
                    ))),
                }
            }
        }
    }

    fn open_websocket_session(
        &self,
        stream: Stream,
        url: &str,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalSession, String> {
        let mut builder = ClientRequestBuilder::new(
            url.parse()
                .map_err(|error| format!("bad exec URL: {error}"))?,
        )
        .with_sub_protocol(PROTOCOL);
        if let Some(authorization) = self.authorization() {
            builder = builder.with_header("Authorization", authorization);
        }
        let request = builder
            .into_client_request()
            .map_err(|error| format!("bad exec request: {error}"))?;

        let (mut socket, _response) =
            tungstenite::client::client(request, stream).map_err(|error| {
                let text = error.to_string();
                if text.contains("400")
                    || text.contains("404")
                    || text.contains("405")
                    || text.contains("426")
                    || text.contains("501")
                {
                    "the API server refused the WebSocket exec handshake".to_string()
                } else {
                    format!("exec handshake failed: {error}")
                }
            })?;

        // The URL cannot carry a size; the remote pty starts at the server's
        // default and learns the real one from the first resize frame.
        let initial = format!(r#"{{"Width":{cols},"Height":{rows}}}"#);
        send_channel(&mut socket, RESIZE, initial.as_bytes())
            .map_err(|error| format!("cannot size the exec pty: {error}"))?;

        // From here on a read must return regularly even while the remote shell
        // is silent, or stdin would never be written.
        socket
            .get_ref()
            .set_read_timeout(Some(READ_POLL))
            .map_err(|error| format!("cannot poll exec socket: {error}"))?;
        socket
            .get_ref()
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|error| format!("cannot arm exec socket: {error}"))?;

        let (input_tx, input_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("cairn-terminal".into())
            .spawn(move || {
                pump(socket, input_rx, output_tx.clone());
                let _ = output_tx.send(TerminalEvent::Closed);
            })
            .map_err(|error| format!("cannot start the terminal thread: {error}"))?;

        Ok(TerminalSession {
            input: input_tx,
            output: output_rx,
            thread: Some(thread),
            transport: "websocket",
        })
    }

    /// Upgrade to SPDY/3.1 and open the four streams `v4.channel.k8s.io`
    /// needs: error, stdin, stdout and resize. TTY sessions merge stderr into
    /// stdout, so there is no stderr stream.
    fn open_spdy_session(
        &self,
        mut stream: Stream,
        target: &ExecTarget,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalSession, String> {
        let mut request = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: {}\r\nUser-Agent: cairn/0.1\r\n",
            target.path_and_query, target.authority, PROTOCOL
        );
        if let Some(authorization) = self.authorization() {
            request.push_str(&format!("Authorization: {authorization}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("cannot send the SPDY upgrade request: {error}"))?;
        stream
            .flush()
            .map_err(|error| format!("cannot send the SPDY upgrade request: {error}"))?;

        let mut buffer = Vec::new();
        let (status, headers) = read_http_head(&mut stream, &mut buffer)?;
        if status != 101 {
            let body = String::from_utf8_lossy(&buffer);
            let snippet = body.trim();
            return Err(if snippet.is_empty() {
                format!("SPDY upgrade was rejected with HTTP {status}")
            } else {
                format!("SPDY upgrade was rejected with HTTP {status}: {}", &snippet[..snippet.len().min(200)])
            });
        }
        let negotiated = headers
            .get("x-stream-protocol-version")
            .cloned()
            .unwrap_or_default();
        if negotiated != PROTOCOL {
            return Err(format!(
                "the server negotiated unexpected exec protocol `{negotiated}`"
            ));
        }

        let mut codec = SpdyCodec::new()?;
        let streams = SpdyStreams {
            stdin: 3,
            stdout: 5,
            error: 1,
            resize: 7,
        };
        for (stream_id, kind) in [
            (streams.error, "error"),
            (streams.stdin, "stdin"),
            (streams.stdout, "stdout"),
            (streams.resize, "resize"),
        ] {
            let frame = codec.syn_stream(stream_id, &[("streamtype", kind)])?;
            stream
                .write_all(&frame)
                .map_err(|error| format!("cannot open the SPDY {kind} stream: {error}"))?;
        }
        let initial = format!("{{\"Width\":{cols},\"Height\":{rows}}}\n");
        stream
            .write_all(&spdy::data_frame(streams.resize, initial.as_bytes(), false))
            .map_err(|error| format!("cannot size the exec pty: {error}"))?;
        stream
            .flush()
            .map_err(|error| format!("cannot size the exec pty: {error}"))?;

        stream
            .set_read_timeout(Some(READ_POLL))
            .map_err(|error| format!("cannot poll exec socket: {error}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|error| format!("cannot arm exec socket: {error}"))?;

        let (input_tx, input_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("cairn-terminal".into())
            .spawn(move || {
                spdy_pump(stream, codec, buffer, streams, input_rx, output_tx.clone());
                let _ = output_tx.send(TerminalEvent::Closed);
            })
            .map_err(|error| format!("cannot start the terminal thread: {error}"))?;

        Ok(TerminalSession {
            input: input_tx,
            output: output_rx,
            thread: Some(thread),
            transport: "spdy",
        })
    }

    fn connect_stream(&self, url: &str) -> Result<Stream, ClientError> {
        let (secure, host, port) = endpoint(url)?;
        let address = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|error| ClientError::Transport(format!("cannot resolve {host}: {error}")))?
            .next()
            .ok_or_else(|| ClientError::Transport(format!("{host} resolved to no address")))?;

        let tcp = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
            .map_err(|error| ClientError::Transport(format!("cannot reach {host}:{port}: {error}")))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let _ = tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

        if !secure {
            return Ok(Stream::Plain(tcp));
        }

        let tls = self.tls().ok_or_else(|| {
            ClientError::Config("the server is wss:// but has no TLS configuration".into())
        })?;
        let name = ServerName::try_from(host.clone())
            .map_err(|_| ClientError::Config(format!("`{host}` is not a valid TLS server name")))?;
        let connection = ClientConnection::new(tls, name)
            .map_err(|error| ClientError::Transport(format!("TLS setup failed: {error}")))?;
        Ok(Stream::Tls(Box::new(StreamOwned::new(connection, tcp))))
    }
}

/// A stream that is either plain TCP (a demo server, a loopback test) or TLS
/// with the kubeconfig's certificate applied.
enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Stream::Plain(tcp) => tcp.set_read_timeout(timeout),
            Stream::Tls(tls) => tls.get_ref().set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Stream::Plain(tcp) => tcp.set_write_timeout(timeout),
            Stream::Tls(tls) => tls.get_ref().set_write_timeout(timeout),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(tcp) => tcp.read(buffer),
            Stream::Tls(tls) => tls.read(buffer),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(tcp) => tcp.write(buffer),
            Stream::Tls(tls) => tls.write(buffer),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(tcp) => tcp.flush(),
            Stream::Tls(tls) => tls.flush(),
        }
    }
}

/// Stream ids of one SPDY exec session. Client-initiated streams use odd ids
/// starting at 1; the order matches `kubectl` (error, stdin, stdout, resize).
struct SpdyStreams {
    stdin: u32,
    stdout: u32,
    error: u32,
    resize: u32,
}

/// Read an HTTP response head, leaving any bytes after the blank line in
/// `buffer` (SPDY frames can arrive in the same TCP segment).
fn read_http_head(
    stream: &mut Stream,
    buffer: &mut Vec<u8>,
) -> Result<(u16, HashMap<String, String>), String> {
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err("the SPDY upgrade response headers are too large".into());
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err("the server closed the connection during the SPDY upgrade".into())
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err("the server did not answer the SPDY upgrade in time".into())
            }
            Err(error) => {
                return Err(format!("cannot read the SPDY upgrade response: {error}"))
            }
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let leftover = buffer[header_end + 4..].to_vec();
    *buffer = leftover;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed SPDY upgrade response `{status_line}`"))?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok((status, headers))
}

/// Pump stdin/resize to SPDY DATA frames and decode incoming frames back into
/// terminal events. No flow-control frames are needed because the Kubernetes
/// server uses spdystream, which does not enforce SPDY/3.1 windows.
fn spdy_pump(
    mut stream: Stream,
    mut codec: SpdyCodec,
    mut buffer: Vec<u8>,
    streams: SpdyStreams,
    input: Receiver<TerminalInput>,
    output: Sender<TerminalEvent>,
) {
    let mut error_bytes: Vec<u8> = Vec::new();
    loop {
        loop {
            match input.try_recv() {
                Ok(TerminalInput::Stdin(bytes)) => {
                    let mut failed = false;
                    for chunk in bytes.chunks(16 * 1024) {
                        if stream
                            .write_all(&spdy::data_frame(streams.stdin, chunk, false))
                            .is_err()
                            || stream.flush().is_err()
                        {
                            failed = true;
                            break;
                        }
                    }
                    if failed {
                        return;
                    }
                }
                Ok(TerminalInput::Resize { cols, rows }) => {
                    let body = format!("{{\"Width\":{cols},\"Height\":{rows}}}\n");
                    if stream
                        .write_all(&spdy::data_frame(streams.resize, body.as_bytes(), false))
                        .is_err()
                        || stream.flush().is_err()
                    {
                        return;
                    }
                }
                Ok(TerminalInput::Close) => return,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        let mut chunk = [0u8; 8192];
        match stream.read(&mut chunk) {
            Ok(0) => {
                if !error_bytes.is_empty() {
                    let _ = output.send(TerminalEvent::Status(status_text(&error_bytes)));
                }
                return;
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => {
                let _ = output.send(TerminalEvent::Status(format!(
                    "connection lost: {error}"
                )));
                return;
            }
        }

        loop {
            match codec.read_frame(&mut buffer) {
                Ok(Some(Frame::Data {
                    stream_id,
                    flags,
                    data,
                })) => {
                    let fin = flags & spdy::FLAG_FIN != 0;
                    if stream_id == streams.stdout || stream_id == streams.error {
                        if stream_id == streams.stdout {
                            if !data.is_empty() {
                                let _ = output.send(TerminalEvent::Output(data));
                            }
                        } else {
                            if !data.is_empty() {
                                error_bytes.extend_from_slice(&data);
                            }
                            if fin {
                                let _ = output.send(TerminalEvent::Status(status_text(
                                    &error_bytes,
                                )));
                                return;
                            }
                        }
                    }
                }
                Ok(Some(Frame::RstStream { stream_id, status })) => {
                    if stream_id == streams.error || stream_id == streams.stdout {
                        let _ = output.send(TerminalEvent::Status(format!(
                            "session ended: stream reset ({status})"
                        )));
                        return;
                    }
                }
                Ok(Some(Frame::GoAway)) => {
                    if !error_bytes.is_empty() {
                        let _ = output.send(TerminalEvent::Status(status_text(&error_bytes)));
                    }
                    return;
                }
                Ok(Some(Frame::SynStream { .. }))
                | Ok(Some(Frame::SynReply { .. }))
                | Ok(Some(Frame::Other)) => {}
                Ok(None) => break,
                Err(error) => {
                    let _ = output.send(TerminalEvent::Status(format!(
                        "SPDY protocol error: {error}"
                    )));
                    return;
                }
            }
        }
    }
}

/// Alternate between writing queued input and reading whatever the remote has
/// produced. Returns when either side closes.
fn pump(
    mut socket: tungstenite::WebSocket<Stream>,
    input: Receiver<TerminalInput>,
    output: Sender<TerminalEvent>,
) {
    loop {
        let mut closing = false;
        loop {
            match input.try_recv() {
                Ok(TerminalInput::Stdin(bytes)) => {
                    if send_channel(&mut socket, STDIN, &bytes).is_err() {
                        closing = true;
                        break;
                    }
                }
                Ok(TerminalInput::Resize { cols, rows }) => {
                    // Go's `remotecommand.TerminalSize` marshals with its
                    // exported field names.
                    let body = format!(r#"{{"Width":{cols},"Height":{rows}}}"#);
                    if send_channel(&mut socket, RESIZE, body.as_bytes()).is_err() {
                        closing = true;
                        break;
                    }
                }
                Ok(TerminalInput::Close) => {
                    let _ = socket.close(None);
                    let _ = socket.flush();
                    closing = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    closing = true;
                    break;
                }
            }
        }
        if closing {
            return;
        }

        match socket.read() {
            Ok(Message::Binary(data)) => {
                let bytes: &[u8] = data.as_ref();
                match bytes.first().copied() {
                    Some(STDOUT) | Some(STDERR) => {
                        let _ = output.send(TerminalEvent::Output(bytes[1..].to_vec()));
                    }
                    Some(STATUS) => {
                        let text = status_text(&bytes[1..]);
                        let _ = output.send(TerminalEvent::Status(text));
                    }
                    Some(CLOSE_SIGNAL) => return,
                    _ => {}
                }
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                return;
            }
            Err(error) => {
                let _ = output.send(TerminalEvent::Status(format!("connection lost: {error}")));
                return;
            }
        }
    }
}

fn send_channel(
    socket: &mut tungstenite::WebSocket<Stream>,
    channel: u8,
    payload: &[u8],
) -> Result<(), tungstenite::Error> {
    let mut frame = Vec::with_capacity(payload.len() + 1);
    frame.push(channel);
    frame.extend_from_slice(payload);
    socket.send(Message::binary(frame))?;
    socket.flush()
}

/// `{"status":"Failure","message":"command terminated with exit code 1"}`
fn status_text(payload: &[u8]) -> String {
    let parsed = serde_json::from_slice::<serde_json::Value>(payload).ok();
    let Some(status) = parsed.as_ref().and_then(|value| value.get("status")) else {
        return String::from_utf8_lossy(payload).trim().to_string();
    };
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("message"))
        .and_then(|message| message.as_str())
        .unwrap_or("");
    let verdict = status.as_str().unwrap_or("unknown");
    if message.is_empty() {
        format!("session ended: {verdict}")
    } else {
        message.to_string()
    }
}

struct ExecTarget {
    /// Full WebSocket URL (`ws://` or `wss://`).
    ws_url: String,
    /// `Host` header value for the SPDY upgrade.
    authority: String,
    /// Path plus query for the exec request.
    path_and_query: String,
}

/// Build the exec request. Both transports hit the same endpoint; only the
/// scheme and upgrade mechanism differ.
fn exec_target(
    base: &str,
    namespace: &str,
    pod: &str,
    container: Option<&str>,
) -> Result<ExecTarget, ClientError> {
    if namespace.is_empty() || pod.is_empty() {
        return Err(ClientError::Config(
            "an exec session needs a namespace and a pod".into(),
        ));
    }
    let (secure, host, port, prefix) = split_base(base)?;
    let scheme = if secure { "wss" } else { "ws" };
    let authority = match port {
        Some(port) if secure && port != 443 => format!("{host}:{port}"),
        Some(port) if !secure && port != 80 => format!("{host}:{port}"),
        _ => host,
    };

    // `sh` is universal; the inner exec replaces it so the pty belongs to the
    // shell the user actually types into. TERM is set because the pod's
    // environment usually has no value for it, and without it full-screen
    // programs fall back to a dumb terminal.
    let command = ["/bin/sh", "-c", "export TERM=xterm-256color; exec /bin/sh"];
    let mut query = String::new();
    for part in command {
        query.push_str("command=");
        query.push_str(&encode(part));
        query.push('&');
    }
    if let Some(container) = container.filter(|name| !name.is_empty()) {
        query.push_str("container=");
        query.push_str(&encode(container));
        query.push('&');
    }
    query.push_str("stdin=true&stdout=true&stderr=true&tty=true");

    let path_and_query = format!(
        "{prefix}/api/v1/namespaces/{}/pods/{}/exec?{query}",
        encode(namespace),
        encode(pod)
    );
    Ok(ExecTarget {
        ws_url: format!("{scheme}://{authority}{path_and_query}"),
        authority,
        path_and_query,
    })
}

/// `scheme://authority/prefix/api/v1/namespaces/.../exec?command=…`
#[cfg(test)]
fn exec_url(
    base: &str,
    namespace: &str,
    pod: &str,
    container: Option<&str>,
) -> Result<String, ClientError> {
    Ok(exec_target(base, namespace, pod, container)?.ws_url)
}

/// Where `connect_stream` has to dial, and whether TLS is required.
fn endpoint(url: &str) -> Result<(bool, String, u16), ClientError> {
    let (secure, host, port, _prefix) = split_base(url)?;
    let port = port.unwrap_or(if secure { 443 } else { 80 });
    Ok((secure, host, port))
}

/// Split an API server URL into scheme, host, explicit port and path prefix.
/// The prefix matters: a kubeconfig server may be `https://gw.example/k8s`.
fn split_base(base: &str) -> Result<(bool, String, Option<u16>, String), ClientError> {
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| ClientError::Config(format!("`{base}` is not an absolute URL")))?;
    let secure = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss");
    let (authority, prefix) = match rest.find('/') {
        Some(index) => (&rest[..index], rest[index..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };

    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, after) = stripped
            .split_once(']')
            .ok_or_else(|| ClientError::Config(format!("bad IPv6 authority `{authority}`")))?;
        let port = after
            .strip_prefix(':')
            .filter(|port| !port.is_empty())
            .map(|port| {
                port.parse::<u16>()
                    .map_err(|_| ClientError::Config(format!("bad port in `{authority}`")))
            })
            .transpose()?;
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => (
                host.to_string(),
                Some(
                    port.parse::<u16>()
                        .map_err(|_| ClientError::Config(format!("bad port in `{authority}`")))?,
                ),
            ),
            _ => (authority.to_string(), None),
        }
    };

    if host.is_empty() {
        return Err(ClientError::Config(format!("`{base}` has no host")));
    }
    Ok((secure, host, port, prefix))
}

/// Percent-encode one query or path component. Everything outside the
/// unreserved set is escaped, which is always valid on the server side.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_url_encodes_the_command_and_keeps_a_server_prefix() {
        let url = exec_url(
            "https://gw.example/k8s",
            "payments",
            "ledger-0",
            Some("app"),
        )
        .expect("url");
        assert!(url.starts_with(
            "wss://gw.example/k8s/api/v1/namespaces/payments/pods/ledger-0/exec?"
        ));
        assert!(url.contains("command=%2Fbin%2Fsh"));
        assert!(url.contains("container=app"));
        assert!(url.contains("stdin=true"));
        assert!(url.contains("tty=true"));
    }

    #[test]
    fn a_demonstration_server_stays_plain_websocket() {
        let url = exec_url("http://127.0.0.1:16443", "default", "pod-1", None).expect("url");
        assert!(url.starts_with("ws://127.0.0.1:16443/api/v1/namespaces/default/pods/pod-1/exec?"));
        assert!(!url.contains("container="));
    }

    #[test]
    fn base_urls_split_into_host_port_and_prefix() {
        assert_eq!(
            split_base("https://api.example:6443/prefix").unwrap(),
            (true, "api.example".into(), Some(6443), "/prefix".into())
        );
        assert_eq!(
            split_base("https://api.example").unwrap(),
            (true, "api.example".into(), None, String::new())
        );
        assert_eq!(
            split_base("https://[::1]:6443").unwrap(),
            (true, "::1".into(), Some(6443), String::new())
        );
        assert!(split_base("api.example").is_err());
    }

    #[test]
    fn a_status_object_becomes_its_message() {
        let text = status_text(
            br#"{"metadata":{},"status":"Failure","message":"command terminated with exit code 127","reason":"NonZeroExitCode","code":126}"#,
        );
        assert_eq!(text, "command terminated with exit code 127");
        assert_eq!(
            status_text(br#"{"status":"Success"}"#),
            "session ended: Success"
        );
    }

    #[test]
    fn encoding_leaves_unreserved_characters_alone() {
        assert_eq!(encode("/bin/sh -c"), "%2Fbin%2Fsh%20-c");
        assert_eq!(encode("a.b_c~d-e9"), "a.b_c~d-e9");
    }
}
