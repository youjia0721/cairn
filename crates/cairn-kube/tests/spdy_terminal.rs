//! SPDY fallback: a server that refuses the WebSocket upgrade and then speaks
//! SPDY/3.1 with the v4 channel streams.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use cairn_kube::client::KubeClient;
use cairn_kube::kubeconfig::KubeContext;
use cairn_kube::spdy::{self, Frame, SpdyCodec};
use cairn_kube::terminal::{TerminalEvent, TerminalInput};

fn context_for(server: String) -> KubeContext {
    KubeContext {
        name: "test".into(),
        cluster: "test".into(),
        server,
        user: "tester".into(),
        namespace: "default".into(),
        token: Some("secret-token".into()),
        ca_path: None,
        ca_data: None,
        cert_path: None,
        cert_data: None,
        key_path: None,
        key_data: None,
        insecure: false,
        username: None,
        password: None,
        exec: None,
        auth_provider: None,
        file: None,
        base_dir: PathBuf::from("."),
    }
}

fn read_head(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> String {
    loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..position]).to_string();
            buffer.drain(..position + 4);
            return head;
        }
        let mut chunk = [0u8; 1024];
        let read = stream.read(&mut chunk).expect("read request");
        assert!(read > 0, "client closed before sending the request");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn read_frame(
    stream: &mut TcpStream,
    codec: &mut SpdyCodec,
    buffer: &mut Vec<u8>,
) -> Frame {
    loop {
        if let Some(frame) = codec.read_frame(buffer).expect("decode frame") {
            return frame;
        }
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).expect("read frame");
        assert!(read > 0, "client closed mid-frame");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

#[test]
fn a_refused_websocket_handshake_falls_back_to_spdy() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");

    let server = thread::spawn(move || {
        // 1) WebSocket attempt: refuse it the way an older API server does.
        let (mut ws_stream, _) = listener.accept().expect("accept ws");
        let mut buffer = Vec::new();
        let ws_request = read_head(&mut ws_stream, &mut buffer);
        assert!(ws_request.starts_with("GET /api/v1/namespaces/default/pods/pod-0/exec?"), "{ws_request}");
        assert!(ws_request.to_ascii_lowercase().contains("upgrade: websocket"));
        let _ = ws_stream.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = ws_stream.flush();
        drop(ws_stream);

        // 2) SPDY fallback: upgrade, accept the client streams, echo output.
        let (mut stream, _) = listener.accept().expect("accept spdy");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut buffer = Vec::new();
        let request = read_head(&mut stream, &mut buffer);
        assert!(request.starts_with("POST /api/v1/namespaces/default/pods/pod-0/exec?"), "{request}");
        assert!(request.contains("Upgrade: SPDY/3.1"), "{request}");
        assert!(request.contains("X-Stream-Protocol-Version: v4.channel.k8s.io"), "{request}");
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: v4.channel.k8s.io\r\n\r\n",
            )
            .expect("101");
        stream.flush().expect("flush 101");

        let mut codec = SpdyCodec::new().expect("codec");
        let mut streams = Vec::new();
        let mut resize_bytes = Vec::new();
        let mut stdin_bytes = Vec::new();
        let mut saw_resize = false;
        let mut saw_stdin = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(saw_resize && saw_stdin) {
            match read_frame(&mut stream, &mut codec, &mut buffer) {
                Frame::SynStream {
                    stream_id, headers,
                } => {
                    let kind = headers
                        .iter()
                        .find(|(name, _)| name == "streamtype")
                        .map(|(_, value)| value.clone())
                        .unwrap_or_default();
                    streams.push((stream_id, kind));
                    // Reply to each stream as it arrives.
                    let reply = codec.syn_reply(stream_id, &[]).expect("reply");
                    stream.write_all(&reply).expect("write reply");
                }
                Frame::Data { stream_id, data, .. } if stream_id == 7 => {
                    resize_bytes.extend_from_slice(&data);
                    saw_resize = true;
                }
                Frame::Data { stream_id, data, .. } if stream_id == 3 => {
                    stdin_bytes.extend_from_slice(&data);
                    saw_stdin = true;
                }
                _ => {}
            }
        }
        stream.flush().expect("flush replies");
        assert_eq!(streams.len(), 4, "expected four client streams: {streams:?}");
        let kinds: Vec<&str> = streams.iter().map(|(_, kind)| kind.as_str()).collect();
        assert_eq!(kinds, vec!["error", "stdin", "stdout", "resize"]);
        assert!(
            String::from_utf8_lossy(&resize_bytes).contains("\"Width\":80"),
            "{}",
            String::from_utf8_lossy(&resize_bytes)
        );
        assert_eq!(stdin_bytes, b"echo hi\r");

        // stdout and the v4 status object on the error stream.
        stream
            .write_all(&spdy::data_frame(5, b"hi from spdy\r\n", false))
            .expect("stdout");
        stream
            .write_all(&spdy::data_frame(
                1,
                br#"{"status":"Failure","message":"command terminated with exit code 1"}"#,
                true,
            ))
            .expect("status");
        stream.flush().expect("flush output");
        thread::sleep(Duration::from_millis(50));
    });

    let client =
        KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let session = client
        .open_terminal("default", "pod-0", None, 80, 24)
        .expect("open terminal over SPDY");
    assert_eq!(session.transport(), "spdy");
    session.send(TerminalInput::Stdin(b"echo hi\r".to_vec()));

    let mut output = Vec::new();
    let mut status = None;
    let mut closed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !closed {
        for event in session.drain() {
            match event {
                TerminalEvent::Output(bytes) => output.extend_from_slice(&bytes),
                TerminalEvent::Status(text) => status = Some(text),
                TerminalEvent::Closed => closed = true,
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(String::from_utf8_lossy(&output), "hi from spdy\r\n");
    assert_eq!(
        status.as_deref(),
        Some("command terminated with exit code 1")
    );
    assert!(closed, "the session should report a close");
    server.join().expect("server");
}
