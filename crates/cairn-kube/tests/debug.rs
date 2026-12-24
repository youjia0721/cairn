//! Adding an ephemeral debug container through the live client.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use cairn_kube::client::KubeClient;
use cairn_kube::kubeconfig::KubeContext;
use serde_json::json;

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

fn read_request(stream: &mut std::net::TcpStream) -> (String, String, String) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("request line");
    let mut content_length = 0usize;
    let mut content_type = String::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("header");
        if header.trim().is_empty() {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
        if let Some(value) = header.strip_prefix("Content-Type:") {
            content_type = value.trim().to_string();
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).expect("body");
    let request_line = line.trim_end().to_string();
    let method_path: Vec<&str> = request_line.split_whitespace().take(2).collect();
    (
        method_path.first().copied().unwrap_or("").to_string(),
        method_path.get(1).copied().unwrap_or("").to_string(),
        format!("{content_type}\n{}", String::from_utf8_lossy(&body)),
    )
}

#[test]
fn adding_a_debug_container_patches_the_subresource_with_a_new_entry() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let server_seen = seen.clone();
    let server = thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut stream = stream.expect("accept");
            let request = read_request(&mut stream);
            let (method, path, _) = request.clone();
            server_seen.lock().unwrap().push(request);
            let body = match (method.as_str(), path.as_str()) {
                ("GET", "/api/v1/namespaces/payments/pods/ledger-0") => json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {"name": "ledger-0", "namespace": "payments"},
                    "spec": {"containers": [{"name": "ledger", "image": "ledger:1"}]}
                }),
                ("PATCH", "/api/v1/namespaces/payments/pods/ledger-0/ephemeralcontainers") => json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {"name": "ledger-0", "namespace": "payments"},
                    "spec": {
                        "containers": [{"name": "ledger", "image": "ledger:1"}],
                        "ephemeralContainers": [{"name": "debug", "image": "busybox:1.36"}]
                    }
                }),
                other => panic!("unexpected request {other:?}"),
            };
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    let client =
        KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let container =
        cairn_kube::debug::ephemeral_container("debug", "busybox:1.36", Some("ledger")).unwrap();
    let updated = client
        .add_ephemeral_container("payments", "ledger-0", &container)
        .expect("ephemeral container added");
    assert_eq!(
        updated
            .pointer("/spec/ephemeralContainers/0/name")
            .and_then(|value| value.as_str()),
        Some("debug")
    );
    server.join().expect("server");

    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let (_, _, patch) = requests.iter().find(|(method, _, _)| method == "PATCH").unwrap();
    assert!(
        patch.starts_with("application/strategic-merge-patch+json\n"),
        "expected a strategic merge patch, got {patch}"
    );
    let body: serde_json::Value = serde_json::from_str(patch.split_once('\n').unwrap().1).unwrap();
    assert_eq!(
        body,
        json!({"spec": {"ephemeralContainers": [{
            "name": "debug",
            "image": "busybox:1.36",
            "stdin": true,
            "tty": true,
            "targetContainerName": "ledger"
        }]}})
    );
}

#[test]
fn a_name_already_used_by_a_regular_container_is_rejected_before_patching() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = read_request(&mut stream);
        let body = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "ledger-0", "namespace": "payments"},
            "spec": {"containers": [{"name": "ledger", "image": "ledger:1"}]}
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    });
    let client =
        KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let container = cairn_kube::debug::ephemeral_container("ledger", "busybox", None).unwrap();
    let error = client
        .add_ephemeral_container("payments", "ledger-0", &container)
        .err()
        .expect("duplicate name must be rejected");
    assert!(error.to_string().contains("already exists"), "{error}");
    server.join().expect("server");
}

#[test]
fn a_node_shell_pod_is_created_in_the_pod_collection_and_deleted_by_name() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let server_seen = seen.clone();
    let server = thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut stream = stream.expect("accept");
            let request = read_request(&mut stream);
            let (method, path, _) = request.clone();
            server_seen.lock().unwrap().push(request);
            let (status, body) = match (method.as_str(), path.as_str()) {
                ("POST", "/api/v1/namespaces/default/pods") => (
                    "201 Created",
                    json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "shell-1"}})
                        .to_string(),
                ),
                ("DELETE", "/api/v1/namespaces/default/pods/shell-1") => {
                    ("200 OK", json!({"status": "Success"}).to_string())
                }
                other => panic!("unexpected request {other:?}"),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    let client =
        KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let body =
        cairn_kube::debug::node_shell_pod("worker-1", "default", "shell-1", "netshoot:1").unwrap();
    let created = client.create_pod("default", &body).expect("create pod");
    assert_eq!(
        created.pointer("/metadata/name").and_then(|value| value.as_str()),
        Some("shell-1")
    );
    client.delete_pod("default", "shell-1").expect("delete pod");
    server.join().expect("server");

    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[0].0, "POST");
    assert!(requests[0].2.contains("\"hostPID\":true"), "{}", requests[0].2);
    assert_eq!(requests[1].0, "DELETE");
    assert_eq!(requests[1].1, "/api/v1/namespaces/default/pods/shell-1");
}

#[test]
fn a_namespace_debug_pod_is_created_and_deleted_without_touching_the_source_pod() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let server_seen = seen.clone();
    let server = thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut stream = stream.expect("accept");
            let request = read_request(&mut stream);
            let (method, path, _) = request.clone();
            server_seen.lock().unwrap().push(request);
            let (status, body) = match (method.as_str(), path.as_str()) {
                ("POST", "/api/v1/namespaces/payments/pods") => (
                    "201 Created",
                    json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "cairn-debug-ledger-0-1", "namespace": "payments"}})
                        .to_string(),
                ),
                ("DELETE", "/api/v1/namespaces/payments/pods/cairn-debug-ledger-0-1") => {
                    ("200 OK", json!({"status": "Success"}).to_string())
                }
                other => panic!("unexpected request {other:?}"),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    let client =
        KubeClient::from_context(&context_for(format!("http://{address}"))).expect("client");
    let source = json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": "ledger-0", "namespace": "payments"},
        "spec": {"nodeName": "worker-2", "containers": [{"name": "ledger", "image": "ledger:1"}]}
    });
    let body = cairn_kube::debug::namespace_debug_pod(
        &source,
        "payments",
        "cairn-debug-ledger-0-1",
        "busybox:1.36",
        "debug",
    )
    .expect("debug pod body");
    let created = client.create_pod("payments", &body).expect("create pod");
    assert_eq!(created.pointer("/metadata/name").and_then(|v| v.as_str()), Some("cairn-debug-ledger-0-1"));
    client
        .delete_pod("payments", "cairn-debug-ledger-0-1")
        .expect("delete pod");
    server.join().expect("server");

    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[0].0, "POST");
    assert!(requests[0].1.ends_with("/namespaces/payments/pods"));
    assert!(requests[0].2.contains("\"nodeName\":\"worker-2\""), "{}", requests[0].2);
    assert!(requests[0].2.contains("\"cairn.dev/component\":\"namespace-debug\""), "{}", requests[0].2);
    assert!(!requests[0].2.contains("\"ephemeralContainers\""), "{}", requests[0].2);
    assert_eq!(requests[1].0, "DELETE");
    assert_eq!(requests[1].1, "/api/v1/namespaces/payments/pods/cairn-debug-ledger-0-1");
}
