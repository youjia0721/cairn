//! A real Kubernetes API client.
//!
//! Reads the same kubeconfig `kubectl` reads, speaks HTTPS with the certificate
//! authority and the client certificate it finds there, and lists collections as
//! JSON. Watches are deliberately not implemented: the sync loop below polls,
//! which is honest about what it does and keeps the failure modes simple.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::Value;

use crate::kubeconfig::KubeContext;

#[derive(Debug, Clone)]
pub enum ClientError {
    Config(String),
    Transport(String),
    Api(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Config(what) => write!(f, "configuration: {what}"),
            ClientError::Transport(what) => write!(f, "transport: {what}"),
            ClientError::Api(what) => write!(f, "api: {what}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// A connection to one API server.
pub struct KubeClient {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl KubeClient {
    pub fn from_context(context: &KubeContext) -> Result<KubeClient, ClientError> {
        if context.server.trim().is_empty() {
            return Err(ClientError::Config(format!(
                "context `{}` has no server",
                context.name
            )));
        }
        if context.insecure && context.server.starts_with("https://") {
            return Err(ClientError::Config(
                "insecure-skip-tls-verify is not supported; add a certificate-authority to the context"
                    .into(),
            ));
        }

        let mut builder = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .user_agent("cairn/0.1 (+gpui)");

        if context.server.starts_with("https://") {
            builder = builder.tls_config(tls_config(context)?);
        }

        Ok(KubeClient {
            base: context.server.trim_end_matches('/').to_string(),
            token: context.token.clone(),
            agent: builder.build(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// GET a document and parse it as JSON.
    pub fn get(&self, path: &str) -> Result<Value, ClientError> {
        let body = self.get_text(path)?;
        serde_json::from_str(&body).map_err(|e| ClientError::Api(format!("{path}: {e}")))
    }

    pub fn get_text(&self, path: &str) -> Result<String, ClientError> {
        let mut request = self
            .agent
            .get(&self.url(path))
            .set("Accept", "application/json");
        if let Some(token) = &self.token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.call() {
            Ok(response) => response
                .into_string()
                .map_err(|e| ClientError::Transport(e.to_string())),
            Err(ureq::Error::Status(code, response)) => {
                let body: String = response
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(240)
                    .collect();
                Err(ClientError::Api(format!("HTTP {code} on {path}: {body}")))
            }
            Err(error) => Err(ClientError::Transport(format!("{path}: {error}"))),
        }
    }

    /// Read the tail of one container's log. `follow=false` deliberately: the
    /// UI polls once a second, which keeps a stuck or silent follow stream from
    /// pinning a worker and gives the pane a bounded, cancellable request.
    pub fn pod_logs(
        &self,
        namespace: &str,
        pod: &str,
        container: Option<&str>,
        previous: bool,
        tail_lines: usize,
    ) -> Result<String, ClientError> {
        let mut path = format!(
            "/api/v1/namespaces/{}/pods/{}/log?timestamps=true&tailLines={}",
            encode_segment(namespace),
            encode_segment(pod),
            tail_lines.clamp(1, 5000)
        );
        if let Some(container) = container.filter(|name| !name.is_empty()) {
            path.push_str("&container=");
            path.push_str(&encode_segment(container));
        }
        if previous {
            path.push_str("&previous=true");
        }
        self.get_text(&path)
    }

    /// The server's version, as `/version` reports it.
    pub fn version(&self) -> Option<String> {
        self.get("/version")
            .ok()
            .and_then(|v| v.get("gitVersion")?.as_str().map(|s| s.to_string()))
    }

    /// DELETE an object by path.
    pub fn delete(&self, path: &str) -> Result<(), ClientError> {
        let mut request = self.agent.delete(&self.url(path));
        if let Some(token) = &self.token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.call() {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, response)) => {
                let body: String = response
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(240)
                    .collect();
                Err(ClientError::Api(format!("HTTP {code} on DELETE {path}: {body}")))
            }
            Err(error) => Err(ClientError::Transport(format!("DELETE {path}: {error}"))),
        }
    }

    /// Merge-patch an object. This is what `kubectl scale` and `kubectl annotate`
    /// do under the hood, and what the UI's actions use.
    pub fn merge_patch(&self, path: &str, patch: &Value) -> Result<Value, ClientError> {
        let body = serde_json::to_string(patch)
            .map_err(|e| ClientError::Api(format!("cannot encode patch: {e}")))?;
        let mut request = self
            .agent
            .patch(&self.url(path))
            .set("Content-Type", "application/merge-patch+json")
            .set("Accept", "application/json");
        if let Some(token) = &self.token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.send_string(&body) {
            Ok(response) => {
                let text = response.into_string().unwrap_or_default();
                serde_json::from_str(&text).map_err(|e| ClientError::Api(e.to_string()))
            }
            Err(ureq::Error::Status(code, response)) => {
                let body: String = response
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(240)
                    .collect();
                Err(ClientError::Api(format!("HTTP {code} on PATCH {path}: {body}")))
            }
            Err(error) => Err(ClientError::Transport(format!("PATCH {path}: {error}"))),
        }
    }

    /// Create an object (POST) from a full manifest.
    pub fn create(&self, path: &str, body: &Value) -> Result<Value, ClientError> {
        self.write_json("POST", path, body)
    }

    /// Replace an object (PUT) from a full manifest. The manifest must carry
    /// the current `metadata.resourceVersion`.
    pub fn replace(&self, path: &str, body: &Value) -> Result<Value, ClientError> {
        self.write_json("PUT", path, body)
    }

    fn write_json(&self, method: &str, path: &str, body: &Value) -> Result<Value, ClientError> {
        let payload = serde_json::to_string(body)
            .map_err(|error| ClientError::Api(format!("cannot encode body: {error}")))?;
        let mut request = match method {
            "POST" => self.agent.post(&self.url(path)),
            "PUT" => self.agent.put(&self.url(path)),
            other => return Err(ClientError::Config(format!("unsupported method {other}"))),
        }
        .set("Content-Type", "application/json")
        .set("Accept", "application/json");
        if let Some(token) = &self.token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        match request.send_string(&payload) {
            Ok(response) => {
                let text = response.into_string().unwrap_or_default();
                serde_json::from_str(&text)
                    .map_err(|error| ClientError::Api(format!("{method} {path}: {error}")))
            }
            Err(ureq::Error::Status(code, response)) => {
                let body: String = response
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(400)
                    .collect();
                Err(ClientError::Api(format!(
                    "HTTP {code} on {method} {path}: {body}"
                )))
            }
            Err(error) => Err(ClientError::Transport(format!("{method} {path}: {error}"))),
        }
    }

    /// List a collection. Returns the decoded items.
    pub fn list(&self, path: &str) -> Result<Vec<Value>, ClientError> {
        let doc = self.get(path)?;
        Ok(doc
            .get("items")
            .and_then(|items| items.as_array())
            .cloned()
            .unwrap_or_default())
    }
}

fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{:02X}", *byte)),
        }
    }
    out
}

/// One resource kind the server says it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovered {
    pub kind: String,
    /// `api/v1` or `apis/<group>/<version>`.
    pub prefix: String,
    pub plural: String,
    pub namespaced: bool,
}

/// Ask the API server what it serves: `/api`, `/api/v1`, `/apis`, then each
/// group's preferred version. This is exactly what `kubectl api-resources` does.
pub fn discover(client: &KubeClient) -> Result<Vec<Discovered>, ClientError> {
    let mut found = Vec::new();

    if let Ok(core) = client.get("/api") {
        let versions: Vec<String> = core
            .get("versions")
            .and_then(|v| v.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        for version in versions {
            collect_resources(client, &format!("api/{version}"), &mut found);
        }
    }

    if let Ok(groups) = client.get("/apis") {
        let entries = groups
            .get("groups")
            .and_then(|g| g.as_array())
            .cloned()
            .unwrap_or_default();
        for group in entries {
            let version = group
                .get("preferredVersion")
                .and_then(|v| v.get("groupVersion"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    group
                        .get("versions")
                        .and_then(|v| v.as_array())
                        .and_then(|list| list.first())
                        .and_then(|v| v.get("groupVersion"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                });
            if let Some(group_version) = version {
                collect_resources(client, &format!("apis/{group_version}"), &mut found);
            }
        }
    }

    found.sort_by(|a, b| a.kind.cmp(&b.kind));
    found.dedup_by(|a, b| a.kind == b.kind);
    Ok(found)
}

fn collect_resources(client: &KubeClient, prefix: &str, out: &mut Vec<Discovered>) {
    let Ok(list) = client.get(&format!("/{prefix}")) else {
        return;
    };
    let Some(resources) = list.get("resources").and_then(|r| r.as_array()) else {
        return;
    };
    for resource in resources {
        let Some(name) = resource.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        // Subresources (`pods/log`, `deployments/scale`) are not collections.
        if name.contains('/') {
            continue;
        }
        let Some(kind) = resource.get("kind").and_then(|k| k.as_str()) else {
            continue;
        };
        let verbs: Vec<&str> = resource
            .get("verbs")
            .and_then(|v| v.as_array())
            .map(|list| list.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        if !verbs.contains(&"list") || !verbs.contains(&"get") {
            continue;
        }
        if kind.ends_with("List") || kind.is_empty() {
            continue;
        }
        out.push(Discovered {
            kind: kind.to_string(),
            prefix: prefix.to_string(),
            plural: name.to_string(),
            namespaced: resource
                .get("namespaced")
                .and_then(|n| n.as_bool())
                .unwrap_or(true),
        });
    }
}

fn tls_config(context: &KubeContext) -> Result<Arc<rustls::ClientConfig>, ClientError> {
    let mut roots = RootCertStore::empty();

    match ca_pem(context)? {
        Some(pem) => {
            let mut added = 0;
            for cert in rustls_pemfile::certs(&mut pem.as_bytes()) {
                let cert = cert.map_err(|e| ClientError::Config(format!("bad CA: {e}")))?;
                roots
                    .add(cert)
                    .map_err(|e| ClientError::Config(format!("bad CA: {e}")))?;
                added += 1;
            }
            if added == 0 {
                return Err(ClientError::Config(
                    "certificate-authority-data contained no certificate".into(),
                ));
            }
        }
        None => {
            // No CA in the kubeconfig: fall back to the public roots, which is
            // what a managed cluster with a public endpoint needs.
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
    }

    let builder = rustls::ClientConfig::builder().with_root_certificates(roots);

    let config = match identity(context)? {
        Some((certs, key)) => builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| ClientError::Config(format!("client certificate rejected: {e}")))?,
        None => builder.with_no_client_auth(),
    };

    Ok(Arc::new(config))
}

fn decode_maybe_base64(data: &str) -> Vec<u8> {
    let trimmed = data.trim();
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .unwrap_or_else(|_| trimmed.as_bytes().to_vec())
}

fn read_file_or(path: &Option<String>, data: &Option<String>) -> Option<Vec<u8>> {
    if let Some(data) = data {
        return Some(decode_maybe_base64(data));
    }
    if let Some(path) = path {
        return std::fs::read(path).ok();
    }
    None
}

fn ca_pem(context: &KubeContext) -> Result<Option<String>, ClientError> {
    let Some(bytes) = read_file_or(&context.ca_path, &context.ca_data) else {
        return Ok(None);
    };
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn identity(
    context: &KubeContext,
) -> Result<Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>, ClientError> {
    let Some(cert_bytes) = read_file_or(&context.cert_path, &context.cert_data) else {
        return Ok(None);
    };
    let Some(key_bytes) = read_file_or(&context.key_path, &context.key_data) else {
        return Ok(None);
    };

    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_bytes.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ClientError::Config(format!("bad client certificate: {e}")))?;
    let key = rustls_pemfile::private_key(&mut key_bytes.as_slice())
        .map_err(|e| ClientError::Config(format!("bad client key: {e}")))?
        .ok_or_else(|| ClientError::Config("client key contained no key".into()))?;
    Ok(Some((certs, key)))
}
