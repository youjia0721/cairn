//! Credentials, seen from the wire.
//!
//! The interesting question is not whether a kubeconfig parses but whether the
//! request that leaves the process carries what the file said it would. These
//! tests stand up a socket that records the `Authorization` header of every
//! request and answers with a chosen status, so the assertion is about the
//! bytes on the wire rather than about an internal struct.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cairn_kube::kubeconfig::{ExecSpec, KubeContext};
use cairn_kube::KubeClient;

/// A one-request-at-a-time HTTP endpoint that remembers authentication headers.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start(status: u16, body: &'static str) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let record = seen.clone();
        let flag = stop.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                handle(stream, status, body, &record);
            }
        });
        Server { port, seen, stop }
    }

    fn headers(&self) -> Vec<String> {
        self.seen.lock().expect("seen").clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Unblock `accept` so the thread notices the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn handle(mut stream: TcpStream, status: u16, body: &'static str, seen: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                authorization = value.trim().to_string();
            }
        }
    }
    seen.lock().expect("seen").push(authorization);

    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    // Drain whatever body the request carried before the socket closes.
    let mut sink = Vec::new();
    let _ = reader.take(4096).read_to_end(&mut sink);
}

fn context(server: &Server) -> KubeContext {
    KubeContext {
        name: "test".into(),
        cluster: "test".into(),
        server: format!("http://127.0.0.1:{}", server.port),
        user: "tester".into(),
        namespace: "default".into(),
        token: None,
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
fn a_token_from_the_kubeconfig_reaches_the_request() {
    let server = Server::start(200, r#"{"items":[]}"#);
    let mut ctx = context(&server);
    ctx.token = Some("console-token".into());
    let client = KubeClient::from_context(&ctx).expect("client");
    client.get("/api/v1/nodes").expect("response");
    assert_eq!(server.headers(), vec!["Bearer console-token".to_string()]);
}

#[test]
fn basic_auth_is_encoded_not_guessed() {
    let server = Server::start(200, r#"{"items":[]}"#);
    let mut ctx = context(&server);
    ctx.username = Some("admin".into());
    ctx.password = Some("s3cret".into());
    let client = KubeClient::from_context(&ctx).expect("client");
    client.get("/api/v1/nodes").expect("response");
    // base64("admin:s3cret")
    assert_eq!(server.headers(), vec!["Basic YWRtaW46czNjcmV0".to_string()]);
}

#[test]
fn an_auth_provider_token_is_used_as_a_bearer_token() {
    let server = Server::start(200, r#"{"items":[]}"#);
    let mut ctx = context(&server);
    ctx.auth_provider = Some(("oidc".into(), Some("stored-id-token".into())));
    let client = KubeClient::from_context(&ctx).expect("client");
    assert_eq!(client.credentials(), "auth-provider `oidc` (stored token, not refreshed)");
    client.get("/api/v1/nodes").expect("response");
    assert_eq!(server.headers(), vec!["Bearer stored-id-token".to_string()]);
}

#[test]
fn an_anonymous_context_still_tries_and_says_so_when_refused() {
    let server = Server::start(401, r#"{"message":"Unauthorized"}"#);
    let ctx = context(&server);
    let client = KubeClient::from_context(&ctx).expect("client");
    let error = client.get("/api/v1/nodes").expect_err("401");
    let text = error.to_string();
    assert!(text.contains("HTTP 401"), "{text}");
    assert!(text.contains("credentials: no credential"), "{text}");
    assert!(text.contains("no credential was sent"), "{text}");
    // The request really was anonymous: the server saw no header.
    assert_eq!(server.headers(), vec![String::new()]);
}

/// The reason this whole path exists: a kubeconfig whose only credential is a
/// program. Windows is where this ships, so the fixture is a real `.cmd` that a
/// real process runs.
#[cfg(windows)]
#[test]
fn an_exec_plugin_supplies_the_token() {
    let server = Server::start(200, r#"{"items":[]}"#);
    let dir = std::env::temp_dir().join(format!("cairn-auth-exec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let script = dir.join("plugin.cmd");
    std::fs::write(
        &script,
        "@echo off\r\necho {\"apiVersion\":\"client.authentication.k8s.io/v1beta1\",\"kind\":\"ExecCredential\",\"status\":{\"token\":\"from-exec\"}}\r\n",
    )
    .expect("write plugin");

    let mut ctx = context(&server);
    ctx.exec = Some(ExecSpec {
        command: "cmd".into(),
        args: vec!["/c".into(), script.to_string_lossy().into_owned()],
        env: Vec::new(),
        api_version: "client.authentication.k8s.io/v1beta1".into(),
        interactive_mode: "Never".into(),
        cluster: None,
    });
    let client = KubeClient::from_context(&ctx).expect("client");
    client.get("/api/v1/nodes").expect("response");
    assert_eq!(server.headers(), vec!["Bearer from-exec".to_string()]);
}

/// A plugin that fails is a configuration error with the plugin's own words,
/// not a bare 401 three requests later.
#[cfg(windows)]
#[test]
fn a_failing_plugin_fails_the_connection_with_its_message() {
    let server = Server::start(200, r#"{"items":[]}"#);
    let dir = std::env::temp_dir().join(format!("cairn-auth-fail-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let script = dir.join("plugin.cmd");
    std::fs::write(&script, "@echo off\r\necho session expired 1>&2\r\nexit /b 2\r\n")
        .expect("write plugin");

    let mut ctx = context(&server);
    ctx.exec = Some(ExecSpec {
        command: "cmd".into(),
        args: vec!["/c".into(), script.to_string_lossy().into_owned()],
        env: Vec::new(),
        api_version: "client.authentication.k8s.io/v1beta1".into(),
        interactive_mode: "Never".into(),
        cluster: None,
    });
    let error = match KubeClient::from_context(&ctx) {
        Ok(_) => panic!("the connection should have been refused"),
        Err(error) => error,
    };
    let text = error.to_string();
    assert!(text.contains("session expired"), "{text}");
    assert!(text.contains("context `test`"), "{text}");
}

/// The freeze: a server that accepts and then says nothing used to block the
/// caller for the whole read timeout. `spawn` must hand back a handle at once
/// and let the worker do the waiting.
#[test]
fn connecting_does_not_block_the_caller() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    // Hold the socket open without ever answering.
    let hold = thread::spawn(move || {
        let mut kept = Vec::new();
        for stream in listener.incoming() {
            kept.push(stream);
            if kept.len() > 4 {
                break;
            }
        }
    });

    let mut ctx = context(&Server {
        port,
        seen: Arc::new(Mutex::new(Vec::new())),
        stop: Arc::new(AtomicBool::new(false)),
    });
    ctx.server = format!("http://127.0.0.1:{port}");

    let started = Instant::now();
    let handle = cairn_kube::live::spawn(cairn_kube::ClusterInfo::demo(), ctx);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "spawn blocked for {elapsed:?}"
    );
    assert!(handle.status().is_connecting(), "{:?}", handle.status());
    handle.shutdown();
    drop(hold);
}
