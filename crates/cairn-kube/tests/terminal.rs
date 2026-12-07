//! The interactive exec channel, against a local WebSocket server.
//!
//! The server here speaks the same v4 channel framing Kubernetes does: the
//! first byte of every binary frame is the stream id. That is enough to prove
//! the client's framing, its stdin path and its status handling without a
//! cluster — the TLS half is the same code the HTTP client already exercises.

use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use cairn_kube::client::KubeClient;
use cairn_kube::kubeconfig::KubeContext;
use cairn_kube::terminal::{TerminalEvent, TerminalInput};
use tungstenite::Message;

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

#[test]
fn a_session_carries_stdin_out_and_the_exit_status() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        // Kubernetes echoes the negotiated subprotocol; the client (rightly)
        // refuses a server that ignores the offer, so the test must echo too.
        let mut socket = tungstenite::accept_hdr(
            stream,
            |_request: &tungstenite::handshake::server::Request,
             mut response: tungstenite::handshake::server::Response| {
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    tungstenite::http::HeaderValue::from_static("v4.channel.k8s.io"),
                );
                Ok(response)
            },
        )
        .expect("handshake");

        // The client sizes the pty before it returns, so the first frame is a
        // resize on channel 4.
        let first = socket.read().expect("resize frame");
        if let Message::Binary(data) = first {
            assert_eq!(data[0], 4, "expected a resize frame");
            let size = String::from_utf8_lossy(&data[1..]).to_string();
            assert!(size.contains("\"Width\":80"), "{size}");
        } else {
            panic!("expected a binary resize frame");
        }

        // Then the keystrokes on channel 0.
        let typed = socket.read().expect("stdin frame");
        if let Message::Binary(data) = typed {
            assert_eq!(data[0], 0, "expected a stdin frame");
            assert_eq!(&data[1..], b"echo hi\r");
        } else {
            panic!("expected a binary stdin frame");
        }

        socket
            .send(Message::binary(
                [&[1u8][..], b"hi\r\n"].concat(),
            ))
            .expect("stdout");
        socket
            .send(Message::binary(
                [
                    &[3u8][..],
                    &br#"{"status":"Failure","message":"command terminated with exit code 1"}"#[..],
                ]
                .concat(),
            ))
            .expect("status");
        let _ = socket.close(None);
    });

    let client = KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let session = client
        .open_terminal("default", "pod-0", None, 80, 24)
        .expect("open terminal");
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

    assert_eq!(String::from_utf8_lossy(&output), "hi\r\n");
    assert_eq!(
        status.as_deref(),
        Some("command terminated with exit code 1")
    );
    assert!(closed, "the session should report a close");
    server.join().expect("server");
}

#[test]
fn opening_a_terminal_against_a_dead_server_reports_an_error() {
    // Bind and drop, so the port is almost certainly closed.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    drop(listener);

    let client = KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let error = client
        .open_terminal("default", "pod-0", None, 80, 24)
        .err()
        .expect("a dead server must not produce a session");
    let text = error.to_string();
    assert!(text.contains("cannot reach"), "{text}");
}

#[test]
fn dropping_a_session_closes_the_socket_and_joins_its_thread() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut socket = tungstenite::accept_hdr(
            stream,
            |_request: &tungstenite::handshake::server::Request,
             mut response: tungstenite::handshake::server::Response| {
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    tungstenite::http::HeaderValue::from_static("v4.channel.k8s.io"),
                );
                Ok(response)
            },
        )
        .expect("handshake");
        loop {
            match socket.read() {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = closed_tx.send(());
    });

    let client = KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let session = client
        .open_terminal("default", "pod-0", None, 80, 24)
        .expect("open terminal");
    thread::sleep(Duration::from_millis(150));
    drop(session);

    closed_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the socket must be closed when the session is dropped");
    server.join().expect("server");
}
