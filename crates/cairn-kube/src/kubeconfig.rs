//! kubeconfig: the file every Kubernetes user already has.
//!
//! Every credential mechanism `kubectl` honours is represented here, including
//! the one that matters most in practice: `exec` credential plugins, which is
//! how EKS, AKS, GKE, OKE and every OIDC-fronted cluster hand out tokens. A
//! context whose user entry declares only an `exec` block has no token and no
//! certificate in the file, so a client that reads only those two fields sends
//! no credentials at all and the API server answers 401 — while `kubectl` and
//! Lens, which do run the plugin, connect fine.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use parking_lot::RwLock;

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
    #[serde(rename = "insecure-skip-tls-verify", default, deserialize_with = "lenient_bool")]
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
    #[serde(default, deserialize_with = "lenient_string")]
    pub token: Option<String>,
    #[serde(rename = "tokenFile", default)]
    pub token_file: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub username: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub password: Option<String>,
    /// A command the cluster's vendor ships: `aws`, `gke-gcloud-auth-plugin`,
    /// `kubelogin`, `oidc-login`, … It prints an `ExecCredential`.
    #[serde(default)]
    pub exec: Option<ExecConfig>,
    /// The pre-exec mechanism (OIDC, GCP, Azure). It carries a token that
    /// expires and needs refreshing through a flow this client does not run;
    /// the stored token is still usable until then.
    #[serde(rename = "auth-provider", default)]
    pub auth_provider: Option<AuthProviderEntry>,
}

/// Read a field that is allowed to be `null`.
///
/// `#[serde(default)]` covers a *missing* key; an explicit `null` still fails a
/// `Vec` or a map. `kubelogin` and `aws eks update-kubeconfig` both write
/// `env: null` and `args: null` into real kubeconfigs, so "missing" and "null"
/// have to behave the same or an otherwise valid file is rejected whole.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Accept a string where a string is expected, and a number as its text. Any
/// other type is dropped rather than failing the file: a credential that cannot
/// be read should cost that credential, not every context in the kubeconfig.
fn lenient_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Option::<serde_yaml::Value>::deserialize(deserializer)? {
        Some(serde_yaml::Value::String(text)) => Some(text),
        Some(serde_yaml::Value::Number(number)) => Some(number.to_string()),
        Some(serde_yaml::Value::Bool(flag)) => Some(flag.to_string()),
        _ => None,
    })
}

/// Accept `true` as well as `"true"`. Hand-written and tool-generated
/// kubeconfigs both appear in the wild with the quoted form.
fn lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Option::<serde_yaml::Value>::deserialize(deserializer)? {
        Some(serde_yaml::Value::Bool(flag)) => flag,
        Some(serde_yaml::Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    })
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ExecConfig {
    #[serde(default, deserialize_with = "lenient_string")]
    pub command: Option<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    pub args: Vec<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    pub env: Vec<ExecEnv>,
    #[serde(rename = "apiVersion", default, deserialize_with = "lenient_string")]
    pub api_version: Option<String>,
    #[serde(rename = "interactiveMode", default, deserialize_with = "lenient_string")]
    pub interactive_mode: Option<String>,
    #[serde(rename = "provideClusterInfo", default, deserialize_with = "lenient_bool")]
    pub provide_cluster_info: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ExecEnv {
    #[serde(default, deserialize_with = "lenient_string")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub value: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AuthProviderEntry {
    #[serde(default, deserialize_with = "lenient_string")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    pub config: BTreeMap<String, serde_yaml::Value>,
}

impl AuthProviderEntry {
    /// The token this block stored, as text. OIDC keeps `id-token`; the legacy
    /// GCP and Azure blocks keep `access-token`.
    fn token(&self) -> Option<String> {
        self.config
            .get("id-token")
            .or_else(|| self.config.get("access-token"))
            .and_then(|value| match value {
                serde_yaml::Value::String(text) if !text.trim().is_empty() => {
                    Some(text.trim().to_string())
                }
                _ => None,
            })
    }
}

/// Everything needed to run an exec credential plugin, flattened at parse time
/// so the client does not have to re-read the kubeconfig to authenticate.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExecSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub api_version: String,
    /// `Never`, `IfAvailable` or `Always`. Cairn has no terminal, so `Always`
    /// is refused with a sentence instead of a hung child process.
    pub interactive_mode: String,
    /// The `spec.cluster` object, present only when the context sets
    /// `provideClusterInfo`.
    pub cluster: Option<serde_json::Value>,
}

/// Which mechanism a context authenticates with, for diagnostics. A 401 is
/// undebuggable without it: "no credentials" and "wrong credentials" look
/// identical from the outside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    Exec(String),
    ClientCertificate,
    BearerToken,
    AuthProvider(String),
    Basic(String),
    None,
}

impl CredentialKind {
    /// One sentence naming what was tried, used verbatim in error messages.
    pub fn label(&self) -> String {
        match self {
            CredentialKind::Exec(command) => format!("exec plugin `{command}`"),
            CredentialKind::ClientCertificate => "client certificate".into(),
            CredentialKind::BearerToken => "bearer token".into(),
            CredentialKind::AuthProvider(name) => format!("auth-provider `{name}`"),
            CredentialKind::Basic(user) => format!("basic auth for `{user}`"),
            CredentialKind::None => "no credential".into(),
        }
    }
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
    pub username: Option<String>,
    pub password: Option<String>,
    pub exec: Option<ExecSpec>,
    /// `auth-provider` name and the token it last stored, if any.
    pub auth_provider: Option<(String, Option<String>)>,
    /// The kubeconfig file this context was read from, when it came from one.
    /// `kubectl`-backed transports need `--kubeconfig` for a file that is not
    /// in the default location, even though they also take `--context`.
    pub file: Option<PathBuf>,
    /// Directory of the kubeconfig this context came from. Relative paths in a
    /// kubeconfig are relative to *that file*, not to the process working
    /// directory — a `client-certificate: client.crt` that kubectl resolves
    /// would otherwise be read from wherever Cairn happens to run.
    pub base_dir: PathBuf,
}

impl KubeContext {
    pub fn disk_name(&self) -> String {
        self.name.clone()
    }

    pub fn credential_kind(&self) -> CredentialKind {
        if let Some(exec) = &self.exec {
            return CredentialKind::Exec(exec.command.clone());
        }
        let has_cert = self.cert_data.is_some() || self.cert_path.is_some();
        let has_key = self.key_data.is_some() || self.key_path.is_some();
        if has_cert && has_key {
            return CredentialKind::ClientCertificate;
        }
        if self.token.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            return CredentialKind::BearerToken;
        }
        if let Some((name, Some(_))) = &self.auth_provider {
            return CredentialKind::AuthProvider(name.clone());
        }
        if let Some(user) = self.username.as_deref().filter(|u| !u.is_empty()) {
            return CredentialKind::Basic(user.to_string());
        }
        CredentialKind::None
    }

    /// A half-configured identity is the one case worth refusing before the
    /// network: a certificate without its key cannot be used, and discovering
    /// that from a 401 wastes the operator's time.
    pub fn credential_problem(&self) -> Option<String> {
        let has_cert = self.cert_data.is_some() || self.cert_path.is_some();
        let has_key = self.key_data.is_some() || self.key_path.is_some();
        if has_cert != has_key {
            return Some(format!(
                "user `{}` has a client {} but no client {}",
                self.user,
                if has_cert { "certificate" } else { "key" },
                if has_cert { "key" } else { "certificate" }
            ));
        }
        None
    }

    /// The token an `auth-provider` block carries, if it has one. OIDC keeps
    /// `id-token`; the legacy GCP and Azure blocks keep `access-token`.
    pub fn auth_provider_token(&self) -> Option<&str> {
        self.auth_provider
            .as_ref()
            .and_then(|(_, token)| token.as_deref())
    }
}

/// Files the operator added in Settings. They are process-level discovery
/// configuration, not domain state: the cluster fiber does not depend on them,
/// and a change only affects which contexts the next discovery sees.
static EXTRA_FILES: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();

fn extras() -> &'static RwLock<Vec<PathBuf>> {
    EXTRA_FILES.get_or_init(|| RwLock::new(Vec::new()))
}

/// Replace the operator-specified files. Empty or blank entries are ignored;
/// duplicates keep their first position.
pub fn set_extra_files(files: Vec<PathBuf>) {
    let mut unique: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for file in files {
        if file.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(file.clone()) {
            unique.push(file);
        }
    }
    *extras().write() = unique;
}

pub fn extra_files() -> Vec<PathBuf> {
    extras().read().clone()
}

/// The kubeconfig files this machine has, in precedence order: files the
/// operator named, then `KUBECONFIG`, then the default location.
pub fn candidates() -> Vec<PathBuf> {
    let mut files = extra_files();
    if let Ok(env) = std::env::var("KUBECONFIG") {
        files.extend(config_paths(&env));
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        files.push(PathBuf::from(home).join(".kube").join("config"));
    }
    files
}

/// Split a `KUBECONFIG` value with the platform's own separator.
///
/// Splitting on `:` by hand — which this used to do — destroys every Windows
/// path it is given: `C:\Users\me\.kube\config` becomes `C` and
/// `\Users\me\.kube\config`, both of which fail to read, so the variable was
/// silently ignored on exactly the platform this ships to.
fn config_paths(value: &str) -> Vec<PathBuf> {
    std::env::split_paths(value)
        .filter(|path| !path.as_os_str().is_empty())
        .collect()
}

pub fn load(path: &std::path::Path) -> Result<Vec<KubeContext>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut contexts = parse_in(&text, dir)?;
    for context in &mut contexts {
        context.file = Some(path.to_path_buf());
    }
    Ok(contexts)
}

/// Parse with paths resolved against the current directory. Kept for callers
/// that hold text without its file (tests, pasted configs).
pub fn parse(text: &str) -> Result<Vec<KubeContext>, String> {
    parse_in(text, Path::new("."))
}

/// Parse a kubeconfig whose relative paths are relative to `base_dir`.
pub fn parse_in(text: &str, base_dir: &Path) -> Result<Vec<KubeContext>, String> {
    let (contexts, error) = parse_report(text, base_dir);
    match error {
        // An error only counts as a failure when it left nothing to show.
        Some(error) if contexts.is_empty() => Err(error),
        _ => Ok(contexts),
    }
}

/// Parse a kubeconfig, degrading instead of disappearing.
///
/// Returns the contexts that could be read and, when the file was not fully
/// understood, why. A credential block is the most likely thing to be shaped
/// differently than expected (a vendor CLI emits `env: null`, an old tool writes
/// `"true"`), and losing the file over it hides *every* context — which reads on
/// screen as "0 kubeconfig contexts detected on this machine", i.e. exactly like
/// having no kubeconfig. So: read what can be read, say what could not, and let
/// the operator see a context that fails to authenticate rather than no context
/// at all.
pub fn parse_report(text: &str, base_dir: &Path) -> (Vec<KubeContext>, Option<String>) {
    match serde_yaml::from_str::<KubeConfig>(text) {
        Ok(config) => {
            let contexts = config
                .contexts
                .iter()
                .filter_map(|ctx| {
                    let entry = ctx.context.as_ref()?;
                    let cluster = find_cluster(&config.clusters, &entry.cluster);
                    let user = config
                        .users
                        .iter()
                        .find(|u| u.name == entry.user)
                        .and_then(|u| u.user.as_ref());
                    Some(flatten(ctx.name.clone(), entry, cluster, user, base_dir))
                })
                .collect();
            (contexts, None)
        }
        Err(error) => {
            // Second attempt with only the parts every kubeconfig must have:
            // clusters and contexts, no users. If that works, the operator gets
            // a context list and an honest note that its credentials were not
            // understood.
            let skeleton: Skeleton = match serde_yaml::from_str(text) {
                Ok(skeleton) => skeleton,
                Err(_) => return (Vec::new(), Some(error.to_string())),
            };
            let contexts = skeleton
                .contexts
                .iter()
                .filter_map(|ctx| {
                    let entry = ctx.context.as_ref()?;
                    let cluster = find_cluster(&skeleton.clusters, &entry.cluster);
                    Some(flatten(ctx.name.clone(), entry, cluster, None, base_dir))
                })
                .collect();
            (
                contexts,
                Some(format!(
                    "{error} — partial read: clusters and contexts were kept, credentials were not \
                     understood"
                )),
            )
        }
    }
}

fn find_cluster<'a>(clusters: &'a [Named<ClusterEntry>], name: &str) -> Option<&'a ClusterEntry> {
    clusters
        .iter()
        .find(|candidate| candidate.name == name)
        .and_then(|candidate| candidate.cluster.as_ref())
}

/// `parse_report`'s fallback shape: no `users` at all, so a damaged credential
/// block cannot take the context list with it.
#[derive(Debug, Default, Deserialize)]
struct Skeleton {
    #[serde(default)]
    clusters: Vec<Named<ClusterEntry>>,
    #[serde(default)]
    contexts: Vec<Named<ContextEntry>>,
}

fn flatten(
    name: String,
    entry: &ContextEntry,
    cluster: Option<&ClusterEntry>,
    user: Option<&UserEntry>,
    base_dir: &Path,
) -> KubeContext {
    let server = cluster.map(|c| c.server.clone()).unwrap_or_default();
    KubeContext {
        name,
        cluster: entry.cluster.clone(),
        exec: user
            .and_then(|u| u.exec.as_ref())
            .map(|exec| exec_spec(exec, cluster, &server)),
        auth_provider: user.and_then(|u| u.auth_provider.as_ref()).map(|provider| {
            (
                provider.name.clone().unwrap_or_else(|| "auth-provider".into()),
                provider.token(),
            )
        }),
        username: user.and_then(|u| u.username.clone()).filter(|u| !u.is_empty()),
        password: user.and_then(|u| u.password.clone()),
        server,
        user: entry.user.clone(),
        namespace: entry.namespace.clone().unwrap_or_else(|| "default".into()),
        token: user.and_then(|u| u.token.clone()).or_else(|| {
            user.and_then(|u| u.token_file.as_ref())
                .map(|p| resolve(base_dir, p))
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| s.trim().to_string())
        }),
        ca_path: cluster.and_then(|c| c.certificate_authority.clone()).map(|p| resolve(base_dir, &p)),
        ca_data: cluster.and_then(|c| c.certificate_authority_data.clone()),
        cert_path: user
            .and_then(|u| u.client_certificate.clone())
            .map(|p| resolve(base_dir, &p)),
        cert_data: user.and_then(|u| u.client_certificate_data.clone()),
        key_path: user.and_then(|u| u.client_key.clone()).map(|p| resolve(base_dir, &p)),
        key_data: user.and_then(|u| u.client_key_data.clone()),
        insecure: cluster.map(|c| c.insecure_skip_tls_verify).unwrap_or(false),
        file: None,
        base_dir: base_dir.to_path_buf(),
    }
}

/// Resolve a path the way `kubectl` does: relative entries are relative to the
/// kubeconfig that contains them.
fn resolve(base_dir: &Path, path: &str) -> String {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        path.to_string()
    } else {
        base_dir.join(candidate).to_string_lossy().into_owned()
    }
}

fn exec_spec(
    exec: &ExecConfig,
    cluster: Option<&ClusterEntry>,
    server: &str,
) -> ExecSpec {
    let api_version = exec
        .api_version
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "client.authentication.k8s.io/v1beta1".into());
    let interactive_mode = exec
        .interactive_mode
        .clone()
        .filter(|mode| !mode.trim().is_empty())
        .unwrap_or_else(|| "IfAvailable".into());
    let cluster_info = if exec.provide_cluster_info {
        // The shape client-go documents for `spec.cluster`. Only what the file
        // actually declares is forwarded — inventing fields would be worse than
        // sending none.
        let mut object = serde_json::Map::new();
        object.insert("server".into(), serde_json::Value::String(server.into()));
        if let Some(data) = cluster.and_then(|c| c.certificate_authority_data.clone()) {
            object.insert(
                "certificate-authority-data".into(),
                serde_json::Value::String(data),
            );
        }
        if let Some(ca) = cluster.and_then(|c| c.certificate_authority.clone()) {
            object.insert("certificate-authority".into(), serde_json::Value::String(ca));
        }
        if cluster.map(|c| c.insecure_skip_tls_verify).unwrap_or(false) {
            object.insert(
                "insecure-skip-tls-verify".into(),
                serde_json::Value::Bool(true),
            );
        }
        Some(serde_json::Value::Object(object))
    } else {
        None
    };
    ExecSpec {
        command: exec.command.clone().unwrap_or_default(),
        args: exec.args.clone(),
        env: exec
            .env
            .iter()
            .filter_map(|env| {
                // A half-written env entry is not a reason to drop the whole
                // plugin; it is one variable the plugin will not see.
                let name = env.name.clone()?;
                if name.is_empty() {
                    return None;
                }
                Some((name, env.value.clone().unwrap_or_default()))
            })
            .collect(),
        api_version,
        interactive_mode,
        cluster: cluster_info,
    }
}

/// The name of the `current-context` in the first kubeconfig that declares one.
/// `kubectl` uses this when no context is given; Cairn uses it for
/// `CAIRN_CONNECT=auto`.
pub fn current_context_name() -> Option<String> {
    #[derive(Deserialize)]
    struct Current {
        #[serde(rename = "current-context", default)]
        current_context: Option<String>,
    }

    for path in candidates() {
        if !path.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        // A dedicated shape, not `KubeConfig`: serde skips unknown fields
        // without type-checking them, so a credential block this build does not
        // understand cannot cost the operator their default context.
        let Ok(config) = serde_yaml::from_str::<Current>(&text) else {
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
    discover_report().contexts
}

/// What discovery found, and what it could not read.
///
/// The errors are not incidental: a kubeconfig that fails to parse used to make
/// the whole machine look like it had no kubeconfig, and the settings page said
/// "0 contexts detected" with no hint that anything had gone wrong. A file that
/// could not be fully read now says so, next to the contexts that survived.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub contexts: Vec<KubeContext>,
    pub errors: Vec<String>,
}

pub fn discover_report() -> Discovery {
    let mut discovery = Discovery::default();
    for path in candidates() {
        if !path.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            discovery.errors.push(format!("{}: cannot be read", path.display()));
            continue;
        };
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let (mut contexts, error) = parse_report(&text, dir);
        for context in &mut contexts {
            context.file = Some(path.clone());
        }
        discovery.contexts.append(&mut contexts);
        if let Some(error) = error {
            discovery.errors.push(format!("{}: {error}", path.display()));
        }
    }
    discovery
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

    const EXEC_SAMPLE: &str = r#"
apiVersion: v1
kind: Config
clusters:
- name: eks
  cluster:
    server: https://example.eks.amazonaws.com
    certificate-authority-data: AAA
contexts:
- name: eks
  context:
    cluster: eks
    user: aws
users:
- name: aws
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: aws
      args: ["eks", "get-token", "--cluster-name", "demo"]
      env:
      - name: AWS_PROFILE
        value: work
      interactiveMode: Never
      provideClusterInfo: true
"#;

    #[test]
    fn parses_an_exec_plugin() {
        let contexts = parse(EXEC_SAMPLE).unwrap();
        let exec = contexts[0].exec.as_ref().expect("exec block");
        assert_eq!(exec.command, "aws");
        assert_eq!(exec.args, ["eks", "get-token", "--cluster-name", "demo"]);
        assert_eq!(exec.env, [("AWS_PROFILE".to_string(), "work".to_string())]);
        assert_eq!(exec.api_version, "client.authentication.k8s.io/v1beta1");
        assert_eq!(exec.interactive_mode, "Never");
        // `provideClusterInfo: true` forwards the cluster, and only the fields
        // the file declares.
        let cluster = exec.cluster.as_ref().expect("cluster info");
        assert_eq!(cluster["server"], "https://example.eks.amazonaws.com");
        assert_eq!(cluster["certificate-authority-data"], "AAA");
        assert_eq!(contexts[0].credential_kind(), CredentialKind::Exec("aws".into()));
    }

    #[test]
    fn an_exec_plugin_that_needs_a_terminal_is_marked_interactive() {
        let text = EXEC_SAMPLE.replace("interactiveMode: Never", "interactiveMode: Always");
        let contexts = parse(&text).unwrap();
        assert_eq!(
            contexts[0].exec.as_ref().unwrap().interactive_mode,
            "Always"
        );
    }

    #[test]
    fn an_exec_plugin_without_a_mode_defaults_to_if_available() {
        let text = EXEC_SAMPLE.replace("      interactiveMode: Never\n", "");
        let contexts = parse(&text).unwrap();
        assert_eq!(
            contexts[0].exec.as_ref().unwrap().interactive_mode,
            "IfAvailable"
        );
    }

    /// `kubelogin` and `aws eks update-kubeconfig` between them emit `env: null`
    /// and `args: null`. `#[serde(default)]` covers a missing key, not an
    /// explicit null, so a strict reading of this block fails the whole file —
    /// and a file that fails to parse is reported to the operator as "0
    /// kubeconfig contexts detected", which is indistinguishable from having no
    /// kubeconfig at all.
    #[test]
    fn null_credential_fields_do_not_hide_the_context() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: aks
  cluster:
    server: https://aks.example.com:443
contexts:
- name: aks
  context:
    cluster: aks
    user: clusterUser_aks
users:
- name: clusterUser_aks
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      args: null
      command: kubelogin
      env: null
      installHint: Install kubelogin
      interactiveMode: IfAvailable
      provideClusterInfo: false
"#;
        let contexts = parse(text).expect("the file must still parse");
        assert_eq!(contexts.len(), 1);
        let exec = contexts[0].exec.as_ref().expect("exec block");
        assert_eq!(exec.command, "kubelogin");
        assert!(exec.args.is_empty());
        assert!(exec.env.is_empty());
    }

    #[test]
    fn a_quoted_boolean_is_read_rather_than_rejected() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster:
    server: https://127.0.0.1:6443
    insecure-skip-tls-verify: "true"
contexts:
- name: c
  context: {cluster: c, user: u}
users:
- name: u
  user: {token: t}
"#;
        let contexts = parse(text).expect("the file must still parse");
        assert!(contexts[0].insecure);
    }

    #[test]
    fn a_numeric_token_is_read_as_text() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://127.0.0.1:6443"}
contexts:
- name: c
  context: {cluster: c, user: u}
users:
- name: u
  user: {token: 12345}
"#;
        let contexts = parse(text).expect("the file must still parse");
        assert_eq!(contexts[0].token.as_deref(), Some("12345"));
    }

    /// When a credential block is shaped in a way this build cannot read, the
    /// contexts still have to be visible, and the reason has to be something the
    /// operator can read. A YAML syntax error is beyond saving; a type this
    /// struct does not expect is not, and that is the realistic failure — the
    /// file was written by a tool that emits a field differently.
    #[test]
    fn an_unreadable_credential_block_still_lists_its_contexts() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: prod
  cluster:
    server: https://prod.example.com:6443
contexts:
- name: prod
  context: {cluster: prod, user: admin}
users:
- name: admin
  user:
    exec:
      command: aws
      args: 5
"#;
        let (contexts, error) = parse_report(text, Path::new("."));
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].server, "https://prod.example.com:6443");
        // No credentials were understood, and the message says so rather than
        // pretending the file was fine.
        assert_eq!(contexts[0].credential_kind(), CredentialKind::None);
        let error = error.expect("an error");
        assert!(error.contains("partial read"), "{error}");
    }

    #[test]
    fn relative_paths_belong_to_the_kubeconfig_that_contains_them() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: local
  cluster:
    server: https://127.0.0.1:6443
    certificate-authority: ca.crt
contexts:
- name: local
  context:
    cluster: local
    user: admin
users:
- name: admin
  user:
    client-certificate: admin.crt
    client-key: admin.key
"#;
        let contexts = parse_in(text, Path::new("/home/ops/.kube")).unwrap();
        let ctx = &contexts[0];
        assert!(ctx.ca_path.as_deref().unwrap().ends_with("ca.crt"));
        assert!(ctx.ca_path.as_deref().unwrap().starts_with("/home/ops/.kube"));
        assert!(ctx.cert_path.as_deref().unwrap().ends_with("admin.crt"));
        assert!(ctx.key_path.as_deref().unwrap().ends_with("admin.key"));
        assert_eq!(ctx.credential_kind(), CredentialKind::ClientCertificate);
    }

    #[test]
    fn an_absolute_path_is_left_alone() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster:
    server: https://127.0.0.1:6443
contexts:
- name: c
  context: {cluster: c, user: u}
users:
- name: u
  user:
    client-certificate: /etc/kubernetes/admin.crt
    client-key: /etc/kubernetes/admin.key
"#;
        let contexts = parse_in(text, Path::new("/tmp")).unwrap();
        assert_eq!(
            contexts[0].cert_path.as_deref(),
            Some("/etc/kubernetes/admin.crt")
        );
    }

    #[test]
    fn an_auth_provider_token_is_used_when_it_is_all_there_is() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: oidc
  cluster: {server: "https://api.example.com"}
contexts:
- name: oidc
  context: {cluster: oidc, user: sso}
users:
- name: sso
  user:
    auth-provider:
      name: oidc
      config:
        client-id: cairn
        id-token: eyJhbGciOi
"#;
        let contexts = parse(text).unwrap();
        assert_eq!(contexts[0].auth_provider_token(), Some("eyJhbGciOi"));
        assert_eq!(
            contexts[0].credential_kind(),
            CredentialKind::AuthProvider("oidc".into())
        );
    }

    #[test]
    fn a_certificate_without_its_key_is_reported() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://127.0.0.1:6443"}
contexts:
- name: c
  context: {cluster: c, user: u}
users:
- name: u
  user:
    client-certificate-data: AAAA
"#;
        let contexts = parse(text).unwrap();
        let problem = contexts[0].credential_problem().expect("a problem");
        assert!(problem.contains("certificate"), "{problem}");
        assert!(problem.contains("key"), "{problem}");
    }

    #[test]
    fn a_context_with_nothing_at_all_is_reported_as_such() {
        let text = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://127.0.0.1:6443"}
contexts:
- name: c
  context: {cluster: c, user: u}
users:
- name: u
  user: {}
"#;
        let contexts = parse(text).unwrap();
        assert_eq!(contexts[0].credential_kind(), CredentialKind::None);
    }

    /// The separator is the platform's, so a drive letter is never one.
    #[cfg(windows)]
    #[test]
    fn kubeconfig_variable_keeps_windows_paths_whole() {
        let paths = config_paths(r"C:\Users\me\.kube\config;D:\shared\kube\config");
        assert_eq!(
            paths,
            vec![
                PathBuf::from(r"C:\Users\me\.kube\config"),
                PathBuf::from(r"D:\shared\kube\config"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn kubeconfig_variable_uses_colons_on_unix() {
        let paths = config_paths("/home/me/.kube/config:/etc/kubernetes/admin.conf");
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[1], PathBuf::from("/etc/kubernetes/admin.conf"));
    }

    #[test]
    fn operator_named_files_come_first_and_are_deduplicated() {
        let first = PathBuf::from(r"C://kube//team.yaml");
        let second = PathBuf::from(r"D://kube//prod.yaml");
        set_extra_files(vec![first.clone(), first.clone(), second.clone()]);
        let files = candidates();
        assert_eq!(&files[0..2], &[first, second]);
        set_extra_files(Vec::new());
    }

    #[test]
    fn a_loaded_context_remembers_the_file_it_came_from() {
        let path = std::env::temp_dir().join(format!("cairn-kubeconfig-{}", std::process::id()));
        std::fs::write(
            &path,
            r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://127.0.0.1:6443"}
contexts:
- name: c
  context: {cluster: c, user: u}
users:
- name: u
  user: {token: placeholder}
"#,
        )
        .expect("write");
        let contexts = load(&path).expect("load");
        assert_eq!(contexts[0].file.as_deref(), Some(path.as_path()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_empty_kubeconfig_variable_contributes_nothing() {
        assert!(config_paths("").is_empty());
    }
}
