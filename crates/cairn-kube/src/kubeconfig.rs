//! kubeconfig: the file every Kubernetes user already has.

use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
pub struct KubeConfig {
    #[serde(default)]
    pub clusters: Vec<Named<ClusterEntry>>,
    #[serde(default)]
    pub contexts: Vec<Named<ContextEntry>>,
    #[serde(default)]
    pub users: Vec<Named<UserEntry>>,
    #[serde(rename = "current-context", default)]
    pub current_context: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Named<T> {
    pub name: String,
    #[serde(default)]
    pub cluster: Option<T>,
    #[serde(default)]
    pub context: Option<T>,
    #[serde(default)]
    pub user: Option<T>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ClusterEntry {
    #[serde(default)]
    pub server: String,
    #[serde(rename = "certificate-authority", default)]
    pub certificate_authority: Option<String>,
    #[serde(rename = "certificate-authority-data", default)]
    pub certificate_authority_data: Option<String>,
    #[serde(rename = "insecure-skip-tls-verify", default)]
    pub insecure_skip_tls_verify: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ContextEntry {
    #[serde(default)]
    pub cluster: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub namespace: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct UserEntry {
    #[serde(rename = "client-certificate", default)]
    pub client_certificate: Option<String>,
    #[serde(rename = "client-certificate-data", default)]
    pub client_certificate_data: Option<String>,
    #[serde(rename = "client-key", default)]
    pub client_key: Option<String>,
    #[serde(rename = "client-key-data", default)]
    pub client_key_data: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(rename = "tokenFile", default)]
    pub token_file: Option<String>,
}

/// One usable connection, flattened.
#[derive(Clone, Debug)]
pub struct KubeContext {
    pub name: String,
    pub cluster: String,
    pub server: String,
    pub user: String,
    pub namespace: String,
    pub token: Option<String>,
    pub ca_path: Option<String>,
    pub ca_data: Option<String>,
    pub cert_path: Option<String>,
    pub cert_data: Option<String>,
    pub key_path: Option<String>,
    pub key_data: Option<String>,
    pub insecure: bool,
}

impl KubeContext {
    pub fn disk_name(&self) -> String {
        self.name.clone()
    }
}

/// The kubeconfig files this machine has, in precedence order.
pub fn candidates() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(env) = std::env::var("KUBECONFIG") {
        for part in env.split(';').flat_map(|p| p.split(':')) {
            if !part.trim().is_empty() {
                files.push(PathBuf::from(part.trim()));
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        files.push(PathBuf::from(home).join(".kube").join("config"));
    }
    files
}

pub fn load(path: &std::path::Path) -> Result<Vec<KubeContext>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&text)
}

pub fn parse(text: &str) -> Result<Vec<KubeContext>, String> {
    let config: KubeConfig = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for ctx in &config.contexts {
        let Some(entry) = ctx.context.as_ref() else {
            continue;
        };
        let cluster = config
            .clusters
            .iter()
            .find(|c| c.name == entry.cluster)
            .and_then(|c| c.cluster.as_ref());
        let user = config
            .users
            .iter()
            .find(|u| u.name == entry.user)
            .and_then(|u| u.user.as_ref());
        out.push(KubeContext {
            name: ctx.name.clone(),
            cluster: entry.cluster.clone(),
            server: cluster.map(|c| c.server.clone()).unwrap_or_default(),
            user: entry.user.clone(),
            namespace: entry.namespace.clone().unwrap_or_else(|| "default".into()),
            token: user.and_then(|u| u.token.clone()).or_else(|| {
                user.and_then(|u| u.token_file.as_ref())
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .map(|s| s.trim().to_string())
            }),
            ca_path: cluster.and_then(|c| c.certificate_authority.clone()),
            ca_data: cluster.and_then(|c| c.certificate_authority_data.clone()),
            cert_path: user.and_then(|u| u.client_certificate.clone()),
            cert_data: user.and_then(|u| u.client_certificate_data.clone()),
            key_path: user.and_then(|u| u.client_key.clone()),
            key_data: user.and_then(|u| u.client_key_data.clone()),
            insecure: cluster.map(|c| c.insecure_skip_tls_verify).unwrap_or(false),
        });
    }
    Ok(out)
}

/// The name of the `current-context` in the first kubeconfig that declares one.
/// `kubectl` uses this when no context is given; Cairn uses it for
/// `CAIRN_CONNECT=auto`.
pub fn current_context_name() -> Option<String> {
    for path in candidates() {
        if !path.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(config) = serde_yaml::from_str::<KubeConfig>(&text) else {
            continue;
        };
        if let Some(name) = config.current_context {
            if !name.trim().is_empty() {
                return Some(name);
            }
        }
    }
    None
}

/// Every context discoverable on this machine.
pub fn discover() -> Vec<KubeContext> {
    let mut all = Vec::new();
    for path in candidates() {
        if path.exists() {
            if let Ok(mut found) = load(&path) {
                all.append(&mut found);
            }
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
apiVersion: v1
kind: Config
current-context: dev
clusters:
- name: dev
  cluster:
    server: https://10.0.0.1:6443
    certificate-authority-data: AAA
contexts:
- name: dev
  context:
    cluster: dev
    user: admin
    namespace: platform
users:
- name: admin
  user:
    token: secret
"#;

    #[test]
    fn parses_a_context() {
        let contexts = parse(SAMPLE).unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].server, "https://10.0.0.1:6443");
        assert_eq!(contexts[0].namespace, "platform");
        assert_eq!(contexts[0].token.as_deref(), Some("secret"));
    }

    #[test]
    fn reports_the_current_context() {
        let config: KubeConfig = serde_yaml::from_str(SAMPLE).unwrap();
        assert_eq!(config.current_context.as_deref(), Some("dev"));
    }
}
