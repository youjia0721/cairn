//! # cairn-ai — the BYOK AI assistant component
//!
//! This is a **first-party component** built against `docs/EXTENSIONS.md`:
//!
//! * it has a real manifest ([`manifest`]) with namespaced keys, a declared
//!   external effect and a declared panel;
//! * it is installed as an ordinary `cairn_core::Component`, reconciled by
//!   `Loader::render`, and withdrawn by `retire()` like `kube:cluster`;
//! * `on_dispose` stops the DSH subprocess, so unloading really returns the
//!   process environment to what it was.
//!
//! It deliberately does **not** talk to Kubernetes. The host panel assembles
//! the context (selected object YAML, cluster summary) and executes a proposed
//! action only after the operator confirms it. The component's only external
//! effect is the model request; that request is an emission in the paper's
//! §6.1 sense and is never described as reversible.
//!
//! ## Why the SDK lives in a subprocess
//!
//! The DeepSeek Harness SDK is a Python package that launches the native `dsh`
//! runtime over newline-delimited JSON-RPC. Linking that into a Rust GUI would
//! mean embedding a second language runtime; a supervised subprocess is the
//! honest boundary. The subprocess is created in [`bridge`], its stdout is a
//! small event protocol, and its lifetime is owned by the fiber.

mod bridge;
mod credentials;
mod history;
mod runtime;
mod script;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use cairn_core::{Component, Key};
use cairn_ext::{ExtensionManifest, ExtensionSpec};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use bridge::BridgeEvent;
pub use history::{SessionSummary, list_sessions, load_session};
pub use runtime::{Runtime, SDK_VERSION, bundled_python, find_ready};

/// The concrete binding the host panel resolves. `INTERNAL` keys are host
/// capabilities (like `cluster`), not schema-qualified extension values; the
/// manifest's `cairn.ai/session@1` is the portable description of the same
/// capability for a P2 loader.
pub const HANDLE_KEY: &str = "cairn.ai/session";

/// Manifest shipped in `extensions/cairn.ai.assistant.json` and embedded here so
/// the component and its declaration cannot drift.
pub const MANIFEST_JSON: &str =
    include_str!("../../../extensions/cairn.ai.assistant.json");

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEFAULT_MODEL: &str = "deepseek-v4-flash";
pub const DEFAULT_PROVIDER: &str = "deepseek-official";

/// The wire protocol a gateway speaks.
///
/// DSH itself can talk all four through its `llm-pi-ai` provider registry. The
/// protocol is not cosmetic: it selects the URL suffix and the auth header, so
/// pointing an Anthropic client at an OpenAI endpoint is exactly the 401 this
/// menu exists to prevent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Protocol {
    #[default]
    AnthropicMessages,
    OpenAiChat,
    OpenAiResponses,
    Gemini,
}

impl Protocol {
    pub const ALL: [Protocol; 4] = [
        Protocol::AnthropicMessages,
        Protocol::OpenAiChat,
        Protocol::OpenAiResponses,
        Protocol::Gemini,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Protocol::AnthropicMessages => "anthropic-messages",
            Protocol::OpenAiChat => "openai-chat",
            Protocol::OpenAiResponses => "openai-responses",
            Protocol::Gemini => "gemini",
        }
    }

    pub fn from_id(id: &str) -> Option<Protocol> {
        Protocol::ALL
            .into_iter()
            .find(|protocol| protocol.id() == id.trim().to_ascii_lowercase())
    }

    pub fn label(self) -> &'static str {
        match self {
            Protocol::AnthropicMessages => "Anthropic Messages",
            Protocol::OpenAiChat => "OpenAI Chat Completions",
            Protocol::OpenAiResponses => "OpenAI Responses",
            Protocol::Gemini => "Gemini API",
        }
    }

    /// The adapter id DSH registers in `llm-pi-ai`.
    pub fn api(self) -> &'static str {
        match self {
            Protocol::AnthropicMessages => "anthropic-messages",
            Protocol::OpenAiChat => "openai-completions",
            Protocol::OpenAiResponses => "openai-responses",
            Protocol::Gemini => "google-generative-ai",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Protocol::AnthropicMessages => DEFAULT_BASE_URL,
            Protocol::OpenAiChat | Protocol::OpenAiResponses => "https://api.openai.com/v1",
            Protocol::Gemini => "https://generativelanguage.googleapis.com/v1beta",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Protocol::AnthropicMessages => DEFAULT_MODEL,
            Protocol::OpenAiChat | Protocol::OpenAiResponses => "gpt-4.1-mini",
            Protocol::Gemini => "gemini-2.5-flash",
        }
    }

    pub fn default_context_window(self) -> u32 {
        match self {
            Protocol::AnthropicMessages => 200_000,
            Protocol::OpenAiChat | Protocol::OpenAiResponses => 128_000,
            Protocol::Gemini => 1_000_000,
        }
    }

    pub fn default_max_output_tokens(self) -> u32 {
        8_192
    }

    /// What the adapter appends to the base URL, shown under the field.
    pub fn endpoint_hint(self) -> &'static str {
        match self {
            Protocol::AnthropicMessages => "<base URL>/v1/messages",
            Protocol::OpenAiChat => "<base URL>/chat/completions",
            Protocol::OpenAiResponses => "<base URL>/responses",
            Protocol::Gemini => "<base URL>/models/<model>:streamGenerateContent",
        }
    }

    /// Put the base URL in the shape this adapter expects.
    ///
    /// The adapters append different suffixes, so a URL copied from one
    /// protocol's docs is wrong for another: Anthropic adds `/v1/messages`,
    /// OpenAI adds only `/responses` or `/chat/completions`, and Gemini adds
    /// `/models/...` without a version. Normalizing here keeps the stored value
    /// equal to what is actually requested.
    pub fn normalize_base(self, raw: &str) -> String {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return self.default_base_url().to_string();
        }
        match self {
            Protocol::AnthropicMessages => trimmed
                .strip_suffix("/v1")
                .unwrap_or(trimmed)
                .trim_end_matches('/')
                .to_string(),
            Protocol::OpenAiChat | Protocol::OpenAiResponses => {
                if trimmed.ends_with("/v1") || trimmed.contains("/v1/") {
                    trimmed.to_string()
                } else {
                    format!("{trimmed}/v1")
                }
            }
            Protocol::Gemini => {
                if trimmed.ends_with("/v1beta") {
                    trimmed.to_string()
                } else {
                    format!("{trimmed}/v1beta")
                }
            }
        }
    }
}

pub fn handle_key() -> Key {
    cairn_ext::intern_key(HANDLE_KEY)
}

pub fn manifest() -> ExtensionManifest {
    static MANIFEST: OnceLock<ExtensionManifest> = OnceLock::new();
    MANIFEST
        .get_or_init(|| {
            ExtensionManifest::parse(MANIFEST_JSON)
                .expect("cairn-ai manifest is validated by its unit test")
        })
        .clone()
}

/// The host-compiled component. It declares no coeffects because the panel
/// supplies cluster context; the AI session itself does not depend on a cluster.
pub fn ai_component() -> Component {
    // The name follows the bridge's `ext:<manifest name>` convention so the
    // Extensions inspector can find the fiber without knowing it is built in.
    Component::builder("ext:cairn.ai.assistant")
        .apply(|ctx, _config| {
            // Lazy: creating a workspace/component must not probe Python or
            // start DSH until the assistant is actually used.
            let handle = AiHandle::lazy();
            let key = handle_key();
            let _ = ctx.set(key, handle.clone());
            // Registered after `set`, so LIFO runs shutdown first and only then
            // withdraws the binding (dependents first, Theorem 70).
            let _ = ctx.effect(move |scope| {
                scope.on_dispose(move || handle.shutdown());
            });
            Ok(())
        })
        .build()
}

/// The spec the application appends to its discovered extensions.
pub fn builtin_specs() -> Vec<ExtensionSpec> {
    vec![ExtensionSpec::from_parts(manifest(), ai_component(), true)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The build is missing `runtime/python` (a packaging defect).
    NeedsRuntime,
    NeedsKey,
    Starting,
    Ready,
    Busy,
    Error,
    Stopped,
}

impl Phase {
    pub fn label(&self) -> &'static str {
        match self {
            Phase::NeedsRuntime => "runtime missing",
            Phase::NeedsKey => "needs key",
            Phase::Starting => "starting",
            Phase::Ready => "ready",
            Phase::Busy => "thinking",
            Phase::Error => "error",
            Phase::Stopped => "stopped",
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self, Phase::Busy)
    }

    /// A transient startup state the panel should keep polling through.
    pub fn is_working(&self) -> bool {
        matches!(self, Phase::Starting | Phase::Busy)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Notice,
}

/// One `ask_user_question` batch from the runtime. The runtime blocks until
/// the UI answers, so this is state, not a transient event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserQuestion {
    pub request_id: String,
    pub questions: Vec<QuestionItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionItem {
    pub id: String,
    pub text: String,
    pub detail: Option<String>,
    pub options: Vec<String>,
    pub multi: bool,
}

impl UserQuestion {
    pub fn from_value(request_id: String, value: &Value) -> Option<UserQuestion> {
        let items = value.as_array()?;
        let mut questions = Vec::new();
        for item in items {
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            let text = ["question", "text", "prompt", "title"]
                .iter()
                .find_map(|key| item.get(*key).and_then(Value::as_str))
                .unwrap_or("The assistant needs an answer")
                .to_string();
            let detail = item
                .get("detail")
                .or_else(|| item.get("description"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let options = item
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| match option {
                            Value::String(label) => Some(label.clone()),
                            Value::Object(map) => ["label", "value", "title", "text"]
                                .iter()
                                .find_map(|key| map.get(*key).and_then(Value::as_str))
                                .map(str::to_string),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let multi = ["multiple", "multiSelect", "multi_select", "multi"]
                .iter()
                .any(|key| item.get(*key).and_then(Value::as_bool).unwrap_or(false));
            questions.push(QuestionItem {
                id,
                text,
                detail,
                options,
                multi,
            });
        }
        if questions.is_empty() {
            None
        } else {
            Some(UserQuestion {
                request_id,
                questions,
            })
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionAnswer {
    pub id: String,
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: u64,
    pub role: Role,
    pub text: String,
    /// Streamed reasoning/thinking text, kept separate from the answer.
    pub reasoning: String,
    pub action: Option<ActionProposal>,
    /// Read-only cluster queries the model asked the host to run. The host
    /// executes them, feeds the results back, and the model answers in the
    /// next round; a message with pending calls always ends in `Ready`.
    pub tool_calls: Vec<ToolRequest>,
    pub applied: bool,
    /// Set when a live write was dispatched but the API rejected it. The card
    /// must not keep saying "applied" in that case.
    pub failure: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AiState {
    pub phase: Phase,
    pub messages: Vec<Message>,
    pub model: String,
    pub provider: String,
    pub base_url: String,
    pub key_present: bool,
    pub error: Option<String>,
    /// `sdk-vX · python Y` once the sidecar handshake succeeds.
    pub runtime: Option<String>,
    /// True when the managed venv (or an external CAIRN_PYTHON) imports the SDK.
    pub runtime_ready: bool,
    /// A question the runtime is waiting on; the composer is replaced by the
    /// answer card until it is answered.
    pub pending_question: Option<UserQuestion>,
}

impl Default for AiState {
    fn default() -> Self {
        AiState {
            phase: Phase::NeedsKey,
            messages: Vec::new(),
            model: DEFAULT_MODEL.into(),
            provider: DEFAULT_PROVIDER.into(),
            base_url: DEFAULT_BASE_URL.into(),
            key_present: false,
            error: None,
            runtime: None,
            runtime_ready: false,
            pending_question: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConfigView {
    pub protocol: Protocol,
    pub base_url: String,
    pub model: String,
    pub provider: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub key_present: bool,
    pub runtime_ready: bool,
}

#[derive(Clone, Debug)]
pub struct AiConfig {
    pub protocol: Protocol,
    pub base_url: String,
    pub model: String,
    /// The DSH provider id that matches [`AiConfig::protocol`].
    pub provider: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    /// Test/demo only: the sidecar answers without importing the SDK or calling
    /// a model. The UI labels it `echo (offline)`; it is never silently used
    /// when a key is present.
    pub echo: bool,
    /// DSH session identity. Kept across sidecar restarts so a cancel does not
    /// silently start a new conversation.
    pub session_id: String,
}

/// The non-secret half of the AI configuration. The API key never enters this
/// file; it stays in the Windows Credential Manager.
#[derive(Default, Serialize, Deserialize)]
struct SavedConfig {
    protocol: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
}

fn config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CAIRN_CONFIG_DIR") {
        let dir = PathBuf::from(dir);
        if dir.as_os_str().is_empty() {
            return None;
        }
        return Some(dir.join("ai.json"));
    }
    Some(runtime::ai_root().join("config.json"))
}

/// Where the non-secret AI configuration is stored. The panel shows this path
/// so "did the upgrade keep it?" has a visible answer.
pub fn config_file_path() -> Option<PathBuf> {
    config_path()
}

fn load_saved_config() -> Option<SavedConfig> {
    let path = config_path()?;
    // The primary first, then the copy left by the previous successful save. A
    // truncated write must not silently reset every endpoint and limit.
    for candidate in [path.clone(), path.with_extension("json.bak")] {
        let Ok(text) = std::fs::read_to_string(candidate) else {
            continue;
        };
        if let Ok(saved) = serde_json::from_str::<SavedConfig>(&text) {
            return Some(saved);
        }
    }
    None
}

fn save_saved_config(config: &AiConfig) {
    let Some(path) = config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let saved = SavedConfig {
        protocol: Some(config.protocol.id().to_string()),
        base_url: Some(config.base_url.clone()),
        model: Some(config.model.clone()),
        context_window: Some(config.context_window),
        max_output_tokens: Some(config.max_output_tokens),
    };
    let Ok(text) = serde_json::to_string_pretty(&saved) else {
        return;
    };
    // Write a sibling, keep the last good file as `.bak`, then replace. An
    // interrupted write or an AV scanner holding the old file cannot leave the
    // configuration empty, which is what an upgrade must never do.
    let temp = path.with_extension("json.tmp");
    if std::fs::write(&temp, &text).is_err() {
        return;
    }
    if path.exists() {
        let _ = std::fs::copy(&path, path.with_extension("json.bak"));
    }
    if std::fs::rename(&temp, &path).is_err() {
        let _ = std::fs::write(&path, &text);
    }
}

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| *value > 0)
}

fn new_session_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("cairn-{}-{nanos}", std::process::id())
}

impl AiConfig {
    fn from_env() -> AiConfig {
        let saved = load_saved_config();
        let protocol = std::env::var("CAIRN_AI_PROTOCOL")
            .ok()
            .and_then(|value| Protocol::from_id(&value))
            .or_else(|| {
                saved
                    .as_ref()
                    .and_then(|saved| saved.protocol.as_deref())
                    .and_then(Protocol::from_id)
            })
            .unwrap_or_default();
        let echo = std::env::var("CAIRN_AI_ECHO").as_deref() == Ok("1");
        let base_url = std::env::var("CAIRN_AI_BASE_URL")
            .ok()
            .or_else(|| {
                // The legacy variable only ever meant the Anthropic-compatible
                // DeepSeek endpoint; it must not leak into another protocol.
                if protocol == Protocol::AnthropicMessages {
                    std::env::var("DEEPSEEK_BASE_URL").ok()
                } else {
                    None
                }
            })
            .or_else(|| saved.as_ref().and_then(|saved| saved.base_url.clone()))
            .unwrap_or_else(|| protocol.default_base_url().to_string());
        let model = std::env::var("CAIRN_AI_MODEL")
            .ok()
            .or_else(|| saved.as_ref().and_then(|saved| saved.model.clone()))
            .unwrap_or_else(|| protocol.default_model().to_string());
        let context_window = env_u32("CAIRN_AI_CONTEXT_WINDOW")
            .or_else(|| saved.as_ref().and_then(|saved| saved.context_window))
            .unwrap_or_else(|| protocol.default_context_window());
        let max_output_tokens = env_u32("CAIRN_AI_MAX_TOKENS")
            .or_else(|| saved.as_ref().and_then(|saved| saved.max_output_tokens))
            .unwrap_or_else(|| protocol.default_max_output_tokens());
        let base_url = protocol.normalize_base(&base_url);
        AiConfig {
            provider: if protocol == Protocol::AnthropicMessages && base_url == DEFAULT_BASE_URL {
                DEFAULT_PROVIDER.to_string()
            } else {
                "cairn-gateway".to_string()
            },
            protocol,
            base_url,
            model,
            context_window,
            max_output_tokens,
            echo,
            session_id: new_session_id(),
        }
    }

    fn key_present(&self) -> bool {
        self.echo || credentials::has_key()
    }

    /// `deepseek-official` is the one provider DSH ships with a credential and
    /// endpoint path for. Everything else, including an Anthropic-compatible
    /// gateway, is defined by the patch overlay so its URL and model limits are
    /// ours to set.
    fn uses_builtin_provider(&self) -> bool {
        self.protocol == Protocol::AnthropicMessages && self.base_url == DEFAULT_BASE_URL
    }

    pub fn needs_provider_patch(&self) -> bool {
        !self.uses_builtin_provider()
    }
}

/// Host-captured identity of the cluster state a proposal was created against.
/// The model output cannot set it: `ActionProposal::binding` is skipped by serde
/// and filled by the host when the proposal first becomes visible.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionBinding {
    pub cluster: String,
    pub uid: String,
    #[serde(default)]
    pub resource_version: Option<String>,
}

/// A mutation the assistant proposes. The component never executes it: the
/// host validates the target against the store and asks the operator first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionProposal {
    pub action: String,
    pub resource: String,
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
    #[serde(default)]
    pub replicas: Option<i32>,
    /// Full object manifest for `apply`; the host shows a diff against the
    /// live object before arming the write.
    #[serde(default)]
    pub manifest: Option<String>,
    /// Target revision for `rollback`; omitted means the previous revision.
    #[serde(default)]
    pub revision: Option<i64>,
    #[serde(default)]
    pub reason: String,
    /// Filled by the host when the proposal first becomes visible; never read
    /// from model JSON, so the model cannot choose its own target identity.
    #[serde(skip)]
    pub binding: Option<ActionBinding>,
}

impl ActionProposal {
    /// Extract a fenced ```cairn-action block (or a JSON fence containing an
    /// `action` field). No block, no action: prose alone can never mutate.
    pub fn parse(text: &str) -> Option<ActionProposal> {
        for (lang, body) in fenced_blocks(text) {
            let candidate = lang == "cairn-action"
                || (body.trim_start().starts_with('{') && body.contains("\"action\""));
            if !candidate {
                continue;
            }
            let Ok(proposal) = serde_json::from_str::<ActionProposal>(&body) else {
                continue;
            };
            if proposal.validate().is_ok() {
                return Some(proposal);
            }
        }
        None
    }

    pub fn validate(&self) -> Result<(), String> {
        let action = self.action.to_ascii_lowercase();
        let resource = self.resource.trim();
        let allowed: &[(&str, &[&str])] = &[
            (
                "delete",
                &[
                    "Pod",
                    "Job",
                    "CronJob",
                    "Deployment",
                    "StatefulSet",
                    "DaemonSet",
                    "ReplicaSet",
                    "Service",
                    "Ingress",
                    "ConfigMap",
                    "Secret",
                ],
            ),
            (
                "restart",
                &["Deployment", "StatefulSet", "DaemonSet"],
            ),
            ("scale", &["Deployment", "StatefulSet"]),
            (
                "apply",
                &[
                    "Deployment",
                    "StatefulSet",
                    "DaemonSet",
                    "Service",
                    "ConfigMap",
                    "Ingress",
                    "Job",
                    "CronJob",
                    "Pod",
                ],
            ),
            ("rollback", &["Deployment"]),
            ("cordon", &["Node"]),
            ("uncordon", &["Node"]),
            ("drain", &["Node"]),
        ];
        let Some((_, kinds)) = allowed.iter().find(|(name, _)| *name == action) else {
            return Err(format!("unsupported action `{}`", self.action));
        };
        if !kinds.contains(&resource) {
            return Err(format!(
                "action `{action}` is not allowed for resource `{resource}`"
            ));
        }
        if self.name.trim().is_empty()
            || self.name.contains('/')
            || self.name.chars().any(char::is_whitespace)
        {
            return Err("action target has an invalid name".into());
        }
        if action == "scale" {
            let replicas = self
                .replicas
                .ok_or_else(|| "scale requires `replicas`".to_string())?;
            if !(0..=1000).contains(&replicas) {
                return Err("scale replicas must be between 0 and 1000".into());
            }
        }
        if action == "apply" {
            let manifest = self
                .manifest
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "apply requires `manifest`".to_string())?;
            if manifest.len() > 128 * 1024 {
                return Err("apply manifest is larger than 128 KiB".into());
            }
            let document: Value = serde_yaml::from_str(manifest)
                .map_err(|error| format!("apply manifest is not valid YAML: {error}"))?;
            let kind = document.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind != resource {
                return Err(format!(
                    "apply manifest kind `{kind}` does not match resource `{resource}`"
                ));
            }
            let name = document
                .pointer("/metadata/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != self.name {
                return Err(format!(
                    "apply manifest name `{name}` does not match target `{}`",
                    self.name
                ));
            }
            let manifest_ns = document
                .pointer("/metadata/namespace")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !manifest_ns.is_empty()
                && self.namespace.as_deref().is_some_and(|ns| ns != manifest_ns)
            {
                return Err(format!(
                    "apply manifest namespace `{manifest_ns}` does not match target namespace"
                ));
            }
            if let Some(namespace) = self.namespace.as_deref() {
                if namespace
                    .chars()
                    .any(|c| c.is_whitespace() || c == '/')
                {
                    return Err("action namespace has an invalid form".into());
                }
            }
        }
        if action == "rollback" {
            if let Some(revision) = self.revision {
                if revision < 1 {
                    return Err("rollback revision must be 1 or greater".into());
                }
            }
        }
        Ok(())
    }

    pub fn summary(&self) -> String {
        let target = format!(
            "{} {}{}",
            self.resource,
            self.namespace
                .as_deref()
                .filter(|ns| !ns.is_empty())
                .map(|ns| format!("{ns}/"))
                .unwrap_or_default(),
            self.name
        );
        match self.action.to_ascii_lowercase().as_str() {
            "scale" => format!("scale {target} to {}", self.replicas.unwrap_or(0)),
            "rollback" => match self.revision {
                Some(revision) => format!("rollback {target} to revision {revision}"),
                None => format!("rollback {target} to the previous revision"),
            },
            other => format!("{other} {target}"),
        }
    }

    /// The parsed manifest of an `apply` proposal, with `status` removed. The
    /// host validates kind/name again against the live object before writing.
    pub fn manifest_document(&self) -> Result<Value, String> {
        let text = self
            .manifest
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "apply requires a manifest".to_string())?;
        let mut document: Value =
            serde_yaml::from_str(text).map_err(|error| format!("invalid YAML: {error}"))?;
        if !document.is_object() {
            return Err("the manifest must be a single YAML object".into());
        }
        if let Some(object) = document.as_object_mut() {
            object.remove("status");
        }
        Ok(document)
    }
}

pub const MAX_TOOL_CALLS_PER_TURN: usize = 4;
/// First line of the follow-up prompt that carries tool output back to the
/// model. History extraction ignores it, so tool traffic is not counted as
/// operator prompts.
pub const TOOL_RESULTS_HEADER: &str = "=== CAIRN TOOL RESULTS ===";

/// A read-only cluster query requested by the model. The host validates it
/// against the live store and API before running anything; the model never
/// chooses an arbitrary URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRequest {
    pub tool: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub pod: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub previous: bool,
    #[serde(default)]
    pub tail: Option<u32>,
    #[serde(default)]
    pub reason: String,
}

impl ToolRequest {
    /// Extract up to [`MAX_TOOL_CALLS_PER_TURN`] valid ```cairn-tool blocks.
    pub fn parse_all(text: &str) -> Vec<ToolRequest> {
        let mut out = Vec::new();
        for (lang, body) in fenced_blocks(text) {
            if out.len() >= MAX_TOOL_CALLS_PER_TURN {
                break;
            }
            let candidate = lang == "cairn-tool"
                || (body.trim_start().starts_with('{')
                    && body.contains("\"tool\"")
                    && !body.contains("\"action\""));
            if !candidate {
                continue;
            }
            let Ok(request) = serde_json::from_str::<ToolRequest>(&body) else {
                continue;
            };
            if request.validate().is_ok() {
                out.push(request);
            }
        }
        out
    }

    pub fn validate(&self) -> Result<(), String> {
        let tool = self.tool.to_ascii_lowercase();
        match tool.as_str() {
            "logs" => {
                self.require_ident(self.pod.as_deref(), "pod")?;
                if let Some(container) = self.container.as_deref() {
                    if !valid_ident(container) {
                        return Err("logs container has an invalid name".into());
                    }
                }
                if let Some(namespace) = self.namespace.as_deref() {
                    if !valid_ident(namespace) {
                        return Err("logs namespace has an invalid name".into());
                    }
                }
                if let Some(tail) = self.tail {
                    if !(1..=1000).contains(&tail) {
                        return Err("logs tail must be between 1 and 1000".into());
                    }
                }
            }
            "events" | "list" => {
                for (value, label) in [
                    (self.namespace.as_deref(), "namespace"),
                    (self.kind.as_deref(), "kind"),
                    (self.name.as_deref(), "name"),
                ] {
                    if let Some(value) = value {
                        if !valid_ident(value) {
                            return Err(format!("{tool} {label} has an invalid name"));
                        }
                    }
                }
                if tool == "list" {
                    self.require_ident(self.kind.as_deref(), "kind")?;
                }
            }
            "get" | "related" | "metrics" => {
                self.require_ident(self.kind.as_deref(), "kind")?;
                self.require_ident(self.name.as_deref(), "name")?;
                if let Some(namespace) = self.namespace.as_deref() {
                    if !valid_ident(namespace) {
                        return Err(format!("{tool} namespace has an invalid name"));
                    }
                }
                if tool == "metrics" && !matches!(self.kind.as_deref(), Some("Pod" | "Node")) {
                    return Err("metrics supports Pod and Node only".into());
                }
                if tool == "metrics" && self.kind.as_deref() == Some("Node") {
                    // Nodes are cluster-scoped; a namespace here would be a
                    // malformed query, not a different node.
                    if self.namespace.as_deref().is_some_and(|ns| !ns.is_empty()) {
                        return Err("Node metrics are cluster-scoped".into());
                    }
                }
                if tool == "get" && self.kind.as_deref() == Some("Secret") {
                    // Allowed: the host redacts the payload before it leaves.
                }
            }
            other => return Err(format!("unsupported tool `{other}`")),
        }
        Ok(())
    }

    fn require_ident(&self, value: Option<&str>, label: &str) -> Result<(), String> {
        match value {
            Some(value) if valid_ident(value) => Ok(()),
            _ => Err(format!("{} {label} is missing or invalid", self.tool)),
        }
    }

    pub fn summary(&self) -> String {
        let target = match (&self.kind, &self.name) {
            (Some(kind), Some(name)) => format!(
                "{kind} {}{}",
                self.namespace
                    .as_deref()
                    .filter(|ns| !ns.is_empty())
                    .map(|ns| format!("{ns}/"))
                    .unwrap_or_default(),
                name
            ),
            _ => self
                .namespace
                .as_deref()
                .filter(|ns| !ns.is_empty())
                .unwrap_or("cluster")
                .to_string(),
        };
        match self.tool.to_ascii_lowercase().as_str() {
            "logs" => {
                let mut extra = String::new();
                if let Some(container) = self.container.as_deref() {
                    extra.push_str(&format!(" · container {container}"));
                }
                if self.previous {
                    extra.push_str(" · previous");
                }
                format!(
                    "logs {}{}{extra}",
                    self.namespace
                        .as_deref()
                        .filter(|ns| !ns.is_empty())
                        .map(|ns| format!("{ns}/"))
                        .unwrap_or_default(),
                    self.pod.as_deref().unwrap_or("")
                )
            }
            "events" => {
                let mut out = format!("events {target}");
                if let Some(kind) = self.kind.as_deref() {
                    out.push_str(&format!(" · {kind}"));
                    if let Some(name) = self.name.as_deref() {
                        out.push_str(&format!("/{name}"));
                    }
                }
                out
            }
            other => format!("{other} {target}"),
        }
    }
}

fn valid_ident(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Remove the machine-readable action and tool fences before displaying prose.
pub fn strip_action_block(text: &str) -> String {
    let mut out = String::new();
    let parts: Vec<&str> = text.split("```").collect();
    for (index, part) in parts.iter().enumerate() {
        if index % 2 == 1 {
            let (lang, _) = part.split_once('\n').unwrap_or(("", part));
            if lang.trim().eq_ignore_ascii_case("cairn-action")
                || lang.trim().eq_ignore_ascii_case("cairn-tool")
            {
                continue;
            }
            out.push_str("```");
            out.push_str(part);
            out.push_str("```");
        } else {
            out.push_str(part);
        }
    }
    out.trim().to_string()
}

fn fenced_blocks(text: &str) -> Vec<(String, String)> {
    let parts: Vec<&str> = text.split("```").collect();
    let mut blocks = Vec::new();
    for index in (1..parts.len()).step_by(2) {
        let part = parts[index];
        let (lang, body) = part.split_once('\n').unwrap_or(("", part));
        blocks.push((lang.trim().to_ascii_lowercase(), body.trim().to_string()));
    }
    blocks
}

/// Redact the payload of a Secret before it leaves the process in a prompt.
/// Metadata (name, namespace, keys) stays, values never do. The annotation
/// `kubectl.kubernetes.io/last-applied-configuration` stores an older full
/// manifest — including base64 `data` — so its value is redacted too.
pub fn redact_secret(kind: &str, value: &mut Value) {
    if kind != "Secret" {
        return;
    }
    for field in ["data", "stringData"] {
        if let Some(map) = value.get_mut(field).and_then(Value::as_object_mut) {
            for item in map.values_mut() {
                *item = json!("<redacted>");
            }
        }
    }
    if let Some(annotations) = value
        .get_mut("metadata")
        .and_then(|metadata| metadata.get_mut("annotations"))
        .and_then(Value::as_object_mut)
    {
        if annotations.contains_key("kubectl.kubernetes.io/last-applied-configuration") {
            annotations.insert(
                "kubectl.kubernetes.io/last-applied-configuration".into(),
                json!("<redacted>"),
            );
        }
    }
}

pub fn compose_prompt(context: &str, question: &str) -> String {
    let context = truncate_chars(context.trim(), 16_000);
    let question = truncate_chars(question.trim(), 4_000);
    format!(
        "You are Cairn's Kubernetes assistant, embedded in a desktop IDE.\n\
         Answer with concrete, operator-grade steps. Prefer kubectl-equivalent reasoning, \
         cite object names and namespaces exactly, and say when the evidence is insufficient.\n\n\
         === CLUSTER CONTEXT ===\n{context}\n\n\
         === OPERATOR REQUEST ===\n{question}\n\n\
         === READ-ONLY TOOL PROTOCOL ===\n\
         The context above may be incomplete. You may request read-only evidence first with up to \
         4 fenced blocks like:\n\
         ```cairn-tool\n\
         {{\"tool\":\"logs|events|get|list|metrics|related\",\"namespace\":\"ns\",\"pod\":\"pod-name\",\
         \"kind\":\"Pod\",\"name\":\"object\",\"container\":\"c\",\"previous\":false,\"tail\":200,\
         \"reason\":\"why\"}}\n\
         ```\n\
         - logs: pod logs (pod; optional namespace, container, previous, tail 1-1000)\n\
         - events: events for the namespace or one object (optional namespace, kind, name)\n\
         - get: one live object (kind, name; optional namespace); Secret payloads are redacted\n\
         - list: objects of one kind (kind; optional namespace), capped at 50\n\
         - metrics: current CPU/memory of a Pod or Node (kind, name; optional namespace)\n\
         - related: owner chain, Services/Ingress/PVC/Node relations (kind, name; optional namespace)\n\
         The host runs these queries and sends the results back in the next message. Never invent \
         a result. Omit tool blocks when the context already answers the question.\n\n\
         === ACTION PROTOCOL ===\n\
         You may propose at most one mutating action. Do not claim it was executed and do not \
         invent a result. If an action would help, end the reply with a fenced block:\n\
         ```cairn-action\n\
         {{\"action\":\"delete|restart|scale|apply|rollback|cordon|uncordon|drain\",\
         \"resource\":\"Pod|Deployment|StatefulSet|DaemonSet|Job|CronJob|ReplicaSet|Service|Ingress|ConfigMap|Secret|Node\",\
         \"namespace\":\"ns\",\"name\":\"object\",\"replicas\":0,\"revision\":0,\
         \"manifest\":\"<full YAML for apply>\",\"reason\":\"why\"}}\n\
         ```\n\
         - apply: include the complete object in `manifest`; the host shows a diff against the \
         live object and PUTs it after confirmation.\n\
         - rollback: Deployment only; optional `revision` (defaults to the previous revision).\n\
         - cordon, uncordon, drain: Node only; drain evicts controller-owned non-DaemonSet pods.\n\
         Omit the block entirely when no mutation is needed. The operator must confirm it, and \
         cluster writes are irreversible, so never imply otherwise."
    )
}

/// Follow-up prompt that carries host-run tool output back to the model.
pub fn compose_tool_continue(results: &str) -> String {
    let results = truncate_chars(results.trim(), 24_000);
    format!(
        "{TOOL_RESULTS_HEADER}\n{results}\n\n\
         === NEXT STEP ===\n\
         The tool results above were produced by the host, not by the operator. Use them as \
         evidence. If more evidence is needed, request more read-only tools with cairn-tool \
         blocks (at most 4). Otherwise answer the operator's request directly, and propose at \
         most one mutating action with a cairn-action block only if it is needed. Refer to \
         object names and namespaces exactly and summarize log output rather than pasting it \
         verbatim."
    )
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str("\n… (context truncated)");
    out
}

struct Inner {
    config: Mutex<AiConfig>,
    state: Mutex<AiState>,
    bridge: Mutex<Option<bridge::Bridge>>,
    runtime: Mutex<Option<Runtime>>,
    streaming: Mutex<Option<u64>>,
    revision: AtomicU64,
    next_message: AtomicU64,
    stopped: AtomicU64,
    /// Incremented whenever the bridge is replaced. Events from a retired
    /// bridge (its reader thread still draining after `kill`) must not be
    /// mistaken for events of the new one — otherwise a reconfigure appends
    /// "DSH bridge closed" to a session that is already starting again.
    bridge_generation: AtomicU64,
    /// Set once the Python runtime probe and optional DSH startup have run.
    /// Lazy handles stay uninitialized until first use so creating a workspace
    /// does not spawn Python or a sidecar for an assistant nobody opened.
    initialized: AtomicBool,
    /// Claimed by the first caller that schedules the runtime probe, so only
    /// one background thread ever runs it.
    init_started: AtomicBool,
    /// Background thread running the probe for a lazy handle. `shutdown`
    /// takes and joins it so unloading leaves no probe thread behind.
    init_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Paired with `initialized` so blocking callers can wait for the probe
    /// result without polling.
    init_guard: Mutex<()>,
    init_done: Condvar,
    /// Test-only pause inside the probe, used to prove that the read-only
    /// getters do not wait for a slow runtime probe.
    #[cfg(test)]
    init_delay_ms: AtomicU64,
}

/// The handle stored in `Context`. Clones share one DSH subprocess, exactly as
/// `ClusterHandle` clones share one connection.
#[derive(Clone)]
pub struct AiHandle(Arc<Inner>);

impl AiHandle {
    pub fn new() -> AiHandle {
        let handle = AiHandle::lazy();
        handle.ensure_started();
        handle
    }

    /// Build a handle without probing Python or starting DSH. The first call to
    /// `state`, `config`, `ask`, `configure` or `clear_key` runs the probe and
    /// starts the bridge. The AI component uses this so every workspace (and
    /// every parked session) does not pay Python/DSH startup before the dock is
    /// actually opened.
    pub fn lazy() -> AiHandle {
        let config = AiConfig::from_env();
        let key_present = config.key_present();
        let mut state = AiState::default();
        state.model = config.model.clone();
        state.provider = config.provider.clone();
        state.base_url = config.base_url.clone();
        state.key_present = key_present;
        state.phase = Phase::Starting;
        AiHandle(Arc::new(Inner {
            config: Mutex::new(config),
            state: Mutex::new(state),
            bridge: Mutex::new(None),
            runtime: Mutex::new(None),
            streaming: Mutex::new(None),
            revision: AtomicU64::new(0),
            next_message: AtomicU64::new(1),
            stopped: AtomicU64::new(0),
            bridge_generation: AtomicU64::new(0),
            initialized: AtomicBool::new(false),
            init_started: AtomicBool::new(false),
            init_thread: Mutex::new(None),
            init_guard: Mutex::new(()),
            init_done: Condvar::new(),
            #[cfg(test)]
            init_delay_ms: AtomicU64::new(0),
        }))
    }

    /// Start the runtime probe on a background thread (once) and wait until
    /// its result, including an optional bridge start, has been published.
    /// Operations that need the final phase (`ask`, `configure`, `clear_key`,
    /// and `AiHandle::new`) use this. The read-only getters start the same
    /// probe without waiting for it.
    fn ensure_started(&self) {
        Inner::start_init(&self.0);
        self.0.wait_initialized();
    }

    /// Test-only: give the runtime probe an artificial delay.
    #[cfg(test)]
    fn with_init_delay(delay: std::time::Duration) -> AiHandle {
        let handle = AiHandle::lazy();
        handle
            .0
            .init_delay_ms
            .store(delay.as_millis() as u64, Ordering::SeqCst);
        handle
    }

    pub fn state(&self) -> AiState {
        // Kick the probe off if this is the first use, then report whatever
        // is known right now. `state()` is called from the UI render path, so
        // it must never wait for Python to answer.
        Inner::start_init(&self.0);
        self.0.state.lock().clone()
    }

    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::SeqCst)
    }

    /// Lock-free-ish phase read for poll loops: returns the current phase
    /// without cloning the transcript.
    pub fn phase(&self) -> Phase {
        Inner::start_init(&self.0);
        self.0.state.lock().phase
    }

    pub fn config(&self) -> ConfigView {
        Inner::start_init(&self.0);
        let config = self.0.config.lock();
        ConfigView {
            protocol: config.protocol,
            base_url: config.base_url.clone(),
            model: config.model.clone(),
            provider: config.provider.clone(),
            context_window: config.context_window,
            max_output_tokens: config.max_output_tokens,
            key_present: self.0.state.lock().key_present,
            runtime_ready: self.0.runtime.lock().is_some(),
        }
    }

    /// `api_key`: `None` keeps the stored key, `Some("")` deletes it, a
    /// non-empty value is written to the Windows Credential Manager. The key
    /// is never stored in `AiConfig`, a file, or a log.
    pub fn configure(
        &self,
        api_key: Option<String>,
        protocol: Protocol,
        base_url: String,
        model: String,
        context_window: u32,
        max_output_tokens: u32,
    ) -> Result<(), String> {
        if self.0.stopped.load(Ordering::SeqCst) != 0 {
            return Err("the AI component is unloaded".into());
        }
        self.ensure_started();
        if let Some(key) = api_key {
            credentials::save(&key)?;
        }
        let base_url = protocol.normalize_base(&base_url);
        let model = if model.trim().is_empty() {
            protocol.default_model().to_string()
        } else {
            model.trim().to_string()
        };
        let context_window = if context_window == 0 {
            protocol.default_context_window()
        } else {
            context_window
        };
        let max_output_tokens = if max_output_tokens == 0 {
            protocol.default_max_output_tokens()
        } else {
            max_output_tokens
        };
        {
            let mut config = self.0.config.lock();
            // A different endpoint or protocol cannot continue the old DSH
            // session: its replay state is provider-specific. Start a new one;
            // the transcript in this panel is not discarded.
            if config.protocol != protocol
                || config.base_url != base_url
                || config.model != model
            {
                config.session_id = new_session_id();
            }
            config.protocol = protocol;
            config.provider = if protocol == Protocol::AnthropicMessages
                && base_url == DEFAULT_BASE_URL
            {
                DEFAULT_PROVIDER.to_string()
            } else {
                "cairn-gateway".to_string()
            };
            config.base_url = base_url;
            config.model = model;
            config.context_window = context_window;
            config.max_output_tokens = max_output_tokens;
        }
        save_saved_config(&self.0.config.lock().clone());
        self.stop_bridge();
        let runtime = self.0.runtime.lock().clone();
        {
            let config = self.0.config.lock().clone();
            let mut state = self.0.state.lock();
            state.base_url = config.base_url.clone();
            state.model = config.model.clone();
            state.provider = config.provider.clone();
            state.key_present = config.key_present();
            state.error = None;
            state.runtime_ready = runtime.is_some();
            state.runtime = runtime.as_ref().map(|runtime| runtime.label.clone());
            state.phase = if runtime.is_some() {
                if config.key_present() {
                    Phase::Starting
                } else {
                    Phase::NeedsKey
                }
            } else {
                Phase::NeedsRuntime
            };
        }
        self.bump();
        if runtime.is_some() && self.0.config.lock().key_present() {
            self.start_bridge();
        }
        Ok(())
    }

    /// Delete the stored credential. An environment-provided key remains
    /// available by design (the process owner chose it explicitly).
    pub fn clear_key(&self) -> Result<(), String> {
        self.ensure_started();
        if !credentials::has_stored() && credentials::has_environment() {
            return Err(
                "The active key comes from DEEPSEEK_API_KEY; unset that environment variable instead."
                    .into(),
            );
        }
        credentials::delete()?;
        self.stop_bridge();
        let present = self.0.config.lock().key_present();
        {
            let mut state = self.0.state.lock();
            state.key_present = present;
            if !present {
                state.phase = Phase::NeedsKey;
                state.error = None;
            }
        }
        if present && self.0.runtime.lock().is_some() {
            self.start_bridge();
        }
        self.bump();
        Ok(())
    }

    /// Load a persisted DSH session into the transcript and point the bridge
    /// at it, so follow-up prompts continue that conversation. Message ids are
    /// freshly assigned, keeping the panel's retained rich-text views unique.
    pub fn open_session(&self, session_id: &str) -> Result<(), String> {
        if self.0.stopped.load(Ordering::SeqCst) != 0 {
            return Err("the AI component is unloaded".into());
        }
        self.ensure_started();
        if self.0.state.lock().phase.is_busy() {
            return Err("a request is running; cancel it before switching sessions".into());
        }
        let messages: Vec<Message> = history::load_session(session_id)?
            .into_iter()
            .map(|mut message| {
                message.id = self.0.next_message.fetch_add(1, Ordering::SeqCst);
                message
            })
            .collect();
        self.stop_bridge();
        self.0.config.lock().session_id = session_id.to_string();
        self.reset_conversation(messages);
        Ok(())
    }

    /// Start a fresh conversation: a new session id and an empty transcript.
    pub fn new_session(&self) -> Result<(), String> {
        if self.0.stopped.load(Ordering::SeqCst) != 0 {
            return Err("the AI component is unloaded".into());
        }
        self.ensure_started();
        if self.0.state.lock().phase.is_busy() {
            return Err("a request is running; cancel it before starting a new chat".into());
        }
        self.stop_bridge();
        self.0.config.lock().session_id = new_session_id();
        self.reset_conversation(Vec::new());
        Ok(())
    }

    /// Publish a replaced transcript and restart the bridge against the
    /// session id already stored in the configuration.
    fn reset_conversation(&self, messages: Vec<Message>) {
        let runtime = self.0.runtime.lock().clone();
        let key_present = self.0.config.lock().key_present();
        {
            let mut state = self.0.state.lock();
            state.messages = messages;
            state.error = None;
            state.key_present = key_present;
            state.runtime_ready = runtime.is_some();
            state.runtime = runtime.as_ref().map(|runtime| runtime.label.clone());
            state.phase = if runtime.is_some() {
                if key_present {
                    Phase::Starting
                } else {
                    Phase::NeedsKey
                }
            } else {
                Phase::NeedsRuntime
            };
        }
        self.bump();
        if runtime.is_some() && key_present {
            self.start_bridge();
        }
    }

    pub fn ask(&self, question: &str, context: &str) -> Result<(), String> {
        if question.trim().is_empty() {
            return Err("empty prompt".into());
        }
        if self.0.stopped.load(Ordering::SeqCst) != 0 {
            return Err("the AI component is unloaded".into());
        }
        self.ensure_started();
        let phase = self.0.state.lock().phase.clone();
        if phase != Phase::Ready {
            return Err(match phase {
                Phase::NeedsRuntime => "this build is missing runtime/python; reinstall Cairn".into(),
                Phase::NeedsKey => "add an API key in the panel first".into(),
                Phase::Starting => "DSH is still starting; try again in a moment".into(),
                Phase::Busy => "a request is already running".into(),
                Phase::Error => "the DSH session is in an error state; reconfigure it".into(),
                Phase::Stopped => "the AI component is stopped".into(),
                Phase::Ready => unreachable!(),
            });
        }
        if !self.0.state.lock().key_present {
            return Err("no API key configured".into());
        }

        let id = self.0.next_message.fetch_add(1, Ordering::SeqCst);
        *self.0.streaming.lock() = None;
        {
            let mut state = self.0.state.lock();
            state.messages.push(Message {
                id,
                role: Role::User,
                text: question.trim().to_string(),
                reasoning: String::new(),
                action: None,
                tool_calls: Vec::new(),
                applied: false,
                failure: None,
            });
            state.phase = Phase::Busy;
            state.error = None;
        }
        self.bump();

        let prompt = compose_prompt(context, question);
        let payload = json!({"op": "prompt", "id": id, "text": prompt});
        let mut guard = self.0.bridge.lock();
        let Some(bridge) = guard.as_mut() else {
            drop(guard);
            self.fail("DSH bridge is not running".into(), false);
            return Err("DSH bridge is not running".into());
        };
        if let Err(error) = bridge.send(&payload) {
            drop(guard);
            self.fail(format!("cannot reach DSH: {error}"), false);
            return Err(error);
        }
        Ok(())
    }

    /// Send host-run read-only tool results back into the same DSH session.
    /// This is conversation plumbing, not an operator message: no user bubble
    /// is added, and history extraction ignores the follow-up prompt.
    pub fn continue_after_tools(&self, results: &str) -> Result<(), String> {
        if results.trim().is_empty() {
            return Err("no tool results".into());
        }
        if self.0.stopped.load(Ordering::SeqCst) != 0 {
            return Err("the AI component is unloaded".into());
        }
        self.ensure_started();
        let phase = self.0.state.lock().phase.clone();
        if phase != Phase::Ready {
            return Err(match phase {
                Phase::NeedsRuntime => "this build is missing runtime/python; reinstall Cairn".into(),
                Phase::NeedsKey => "add an API key in the panel first".into(),
                Phase::Starting => "DSH is still starting; try again in a moment".into(),
                Phase::Busy => "a request is already running".into(),
                Phase::Error => "the DSH session is in an error state; reconfigure it".into(),
                Phase::Stopped => "the AI component is stopped".into(),
                Phase::Ready => unreachable!(),
            });
        }
        if !self.0.state.lock().key_present {
            return Err("no API key configured".into());
        }
        let id = self.0.next_message.fetch_add(1, Ordering::SeqCst);
        *self.0.streaming.lock() = None;
        {
            let mut state = self.0.state.lock();
            state.phase = Phase::Busy;
            state.error = None;
        }
        self.0.revision.fetch_add(1, Ordering::SeqCst);
        let payload = json!({
            "op": "prompt",
            "id": id,
            "text": compose_tool_continue(results),
        });
        let mut guard = self.0.bridge.lock();
        let Some(bridge) = guard.as_mut() else {
            drop(guard);
            self.fail("DSH bridge is not running".into(), false);
            return Err("DSH bridge is not running".into());
        };
        if let Err(error) = bridge.send(&payload) {
            drop(guard);
            self.fail(format!("cannot reach DSH: {error}"), false);
            return Err(error);
        }
        Ok(())
    }

    /// Append a host-authored notice to the transcript without touching the
    /// bridge (tool loop budget exhausted, cancelled work, and so on).
    pub fn note(&self, text: impl Into<String>) {
        let mut state = self.0.state.lock();
        state.messages.push(Message {
            id: self.0.next_message.fetch_add(1, Ordering::SeqCst),
            role: Role::Notice,
            text: text.into(),
            reasoning: String::new(),
            action: None,
            tool_calls: Vec::new(),
            applied: false,
            failure: None,
        });
        drop(state);
        self.0.revision.fetch_add(1, Ordering::SeqCst);
    }

    /// Abort the current request by replacing the subprocess. The SDK owns the
    /// session log; a new process resumes the same session id on the next ask.
    pub fn cancel(&self) {
        if !self.0.state.lock().phase.is_busy() {
            return;
        }
        self.stop_bridge();
        {
            let mut state = self.0.state.lock();
            state.phase = Phase::Starting;
            state.messages.push(Message {
                id: self.0.next_message.fetch_add(1, Ordering::SeqCst),
                role: Role::Notice,
                text: "request cancelled; DSH restarted".into(),
                reasoning: String::new(),
                action: None,
                tool_calls: Vec::new(),
                applied: false,
                failure: None,
            });
        }
        self.bump();
        if self.0.config.lock().key_present() {
            self.start_bridge();
        } else {
            self.0.state.lock().phase = Phase::NeedsKey;
        }
    }

    /// Send the UI's answer to a pending `ask_user_question` batch. The
    /// sidecar is blocked in its question handler; this releases it.
    pub fn answer(&self, request_id: &str, answers: Vec<QuestionAnswer>) -> Result<(), String> {
        let payload = json!({
            "op": "answer",
            "request_id": request_id,
            "answers": answers.into_iter().map(|answer| {
                let mut value = json!({
                    "id": answer.id,
                    "selected": answer.selected,
                });
                if let Some(custom) = answer.custom.filter(|text| !text.trim().is_empty()) {
                    value["custom"] = Value::String(custom);
                }
                value
            }).collect::<Vec<_>>(),
        });
        let mut guard = self.0.bridge.lock();
        let Some(bridge) = guard.as_mut() else {
            return Err("DSH bridge is not running".into());
        };
        bridge.send(&payload)?;
        drop(guard);
        if let Some(question) = self.0.state.lock().pending_question.as_ref() {
            if question.request_id == request_id {
                self.0.state.lock().pending_question = None;
            }
        }
        self.bump();
        Ok(())
    }

    /// Attach the host-captured cluster/UID/resourceVersion binding the first
    /// time a proposal is observed. An already-bound proposal is never rebound,
    /// so switching clusters cannot redirect an existing confirmation card.
    pub fn bind_action(&self, message_id: u64, binding: ActionBinding) -> bool {
        let mut state = self.0.state.lock();
        let Some(message) = state.messages.iter_mut().find(|m| m.id == message_id) else {
            return false;
        };
        let Some(action) = message.action.as_mut() else {
            return false;
        };
        if action.binding.is_some() {
            return false;
        }
        action.binding = Some(binding);
        drop(state);
        self.bump();
        true
    }

    pub fn mark_applied(&self, message_id: u64) {
        let mut state = self.0.state.lock();
        if let Some(message) = state.messages.iter_mut().find(|m| m.id == message_id) {
            message.applied = true;
            message.failure = None;
        }
        drop(state);
        self.bump();
    }

    /// The live API rejected the write. Keep the card honest: it stays
    /// unapplied and shows the error the server returned.
    pub fn mark_failed(&self, message_id: u64, error: impl Into<String>) {
        let mut state = self.0.state.lock();
        if let Some(message) = state.messages.iter_mut().find(|m| m.id == message_id) {
            message.applied = false;
            message.failure = Some(error.into());
        }
        drop(state);
        self.bump();
    }

    pub fn shutdown(&self) {
        if self.0.stopped.swap(1, Ordering::SeqCst) != 0 {
            return;
        }
        self.stop_bridge();
        // Join the probe thread before publishing the stopped state: the
        // thread may be inside the Python probe or about to start the bridge,
        // and unloading must leave neither a probe nor a sidecar behind.
        if let Some(thread) = self.0.init_thread.lock().take() {
            let _ = thread.join();
        }
        self.0.publish_initialized();
        let mut state = self.0.state.lock();
        state.phase = Phase::Stopped;
        state.error = None;
        drop(state);
        self.bump();
    }

    fn start_bridge(&self) {
        start_bridge_inner(&self.0);
    }

    fn stop_bridge(&self) {
        // Retire the current generation first: the reader thread may deliver
        // one last event while `shutdown` joins it.
        self.0.bridge_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(mut bridge) = self.0.bridge.lock().take() {
            bridge.shutdown();
        }
    }

    fn fail(&self, message: String, fatal: bool) {
        {
            let mut state = self.0.state.lock();
            state.error = Some(message.clone());
            state.phase = if fatal { Phase::Error } else { Phase::Ready };
            state.messages.push(Message {
                id: self.0.next_message.fetch_add(1, Ordering::SeqCst),
                role: Role::Notice,
                text: message,
                reasoning: String::new(),
                action: None,
                tool_calls: Vec::new(),
                applied: false,
                failure: None,
            });
        }
        self.bump();
    }

    fn bump(&self) {
        self.0.revision.fetch_add(1, Ordering::SeqCst);
    }
}

/// One-time lazy initialization: probe the bundled runtime, publish the
/// resulting phase, and start the DSH bridge when a key is present.
///
/// Runs on the `cairn-ai-init` thread for lazy handles. `shutdown` joins that
/// thread, so every exit path must publish `initialized` (or leave shutdown
/// to wake the waiters after the join).
fn run_init(inner: &Arc<Inner>) {
    if inner.stopped.load(Ordering::SeqCst) != 0 {
        return;
    }
    #[cfg(test)]
    {
        let delay = inner.init_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }
    let config = inner.config.lock().clone();
    let runtime = runtime::find_ready();
    if inner.stopped.load(Ordering::SeqCst) != 0 {
        return;
    }
    let key_present = config.key_present();
    {
        let mut state = inner.state.lock();
        state.model = config.model.clone();
        state.provider = config.provider.clone();
        state.base_url = config.base_url.clone();
        state.key_present = key_present;
        state.runtime_ready = runtime.is_some();
        state.runtime = runtime.as_ref().map(|runtime| runtime.label.clone());
        state.phase = if runtime.is_some() {
            if key_present {
                Phase::Starting
            } else {
                Phase::NeedsKey
            }
        } else {
            // The runtime is part of the distribution. If it is absent, this
            // is a broken build, not something the component can fix online.
            Phase::NeedsRuntime
        };
    }
    let start_bridge = runtime.is_some() && key_present;
    *inner.runtime.lock() = runtime;
    inner.revision.fetch_add(1, Ordering::SeqCst);
    if start_bridge {
        start_bridge_inner(inner);
    }
    inner.publish_initialized();
}

fn start_bridge_inner(inner: &Arc<Inner>) {
    if inner.stopped.load(Ordering::SeqCst) != 0 {
        return;
    }
    let config = inner.config.lock().clone();
    if !config.key_present() {
        inner.state.lock().phase = Phase::NeedsKey;
        return;
    }
    let Some(runtime) = inner.runtime.lock().clone() else {
        inner.state.lock().phase = Phase::NeedsRuntime;
        return;
    };
    {
        let mut state = inner.state.lock();
        state.phase = Phase::Starting;
        state.error = None;
    }
    inner.revision.fetch_add(1, Ordering::SeqCst);
    let generation = inner.bridge_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let weak = Arc::downgrade(inner);
    // Read the credential only for the child start; it is handed to the SDK
    // over stdin and never kept in `AiConfig` or `AiState`.
    let api_key = credentials::load();
    match bridge::Bridge::start(&config, &runtime.python, api_key, move |event| {
        if let Some(inner) = weak.upgrade() {
            if inner.bridge_generation.load(Ordering::SeqCst) == generation {
                inner.on_event(event);
            }
        }
    }) {
        Ok(bridge) => {
            *inner.bridge.lock() = Some(bridge);
        }
        Err(error) => {
            let mut state = inner.state.lock();
            state.phase = Phase::Error;
            state.error = Some(error);
            drop(state);
            inner.revision.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Fold one completed turn into the transcript.
///
/// A failed turn reports no text. Pushing it anyway produced an empty assistant
/// bubble while the header still said "ready", which reads as "the assistant
/// ignored me". Say what happened and leave no blank message behind.
fn apply_final(
    state: &mut AiState,
    streaming: &mut Option<u64>,
    text: String,
    finish: &str,
    next_message: &AtomicU64,
) {
    let action = ActionProposal::parse(&text);
    let tool_calls = ToolRequest::parse_all(&text);
    let text = strip_action_block(&text);
    // A reply that only requests read-only tools is a valid turn, not an
    // empty failure: the host answers it with results and the model continues.
    let empty = text.trim().is_empty() && tool_calls.is_empty();
    if empty {
        if let Some(id) = streaming.take() {
            state
                .messages
                .retain(|message| !(message.id == id && message.text.trim().is_empty()));
        }
    } else if let Some(id) = streaming.take() {
        if let Some(message) = state.messages.iter_mut().find(|m| m.id == id) {
            message.text = text;
            message.action = action;
            message.tool_calls = tool_calls;
            message.applied = false;
            message.failure = None;
        }
    } else {
        state.messages.push(Message {
            id: next_message.fetch_add(1, Ordering::SeqCst),
            role: Role::Assistant,
            text,
            reasoning: String::new(),
            action,
            tool_calls,
            applied: false,
            failure: None,
        });
    }
    state.phase = Phase::Ready;
    if empty {
        let reason = if finish.eq_ignore_ascii_case("error") {
            "the model request failed".to_string()
        } else {
            format!("the model returned no text (finish: {finish})")
        };
        state.error = Some(reason.clone());
        state.messages.push(Message {
            id: next_message.fetch_add(1, Ordering::SeqCst),
            role: Role::Notice,
            text: format!("{reason}. The sidecar reported no further detail."),
            reasoning: String::new(),
            action: None,
            tool_calls: Vec::new(),
            applied: false,
            failure: None,
        });
    } else if finish.eq_ignore_ascii_case("error") {
        state.error = Some("the model ended the turn with an error".into());
    }
}

impl Inner {
    /// Claim the one-time initialization and run it on a background thread.
    /// The thread handle is stored before it can be joined by `shutdown`.
    fn start_init(inner: &Arc<Inner>) {
        if inner.stopped.load(Ordering::SeqCst) != 0 {
            return;
        }
        let mut slot = inner.init_thread.lock();
        if inner.init_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared = Arc::clone(inner);
        match std::thread::Builder::new()
            .name("cairn-ai-init".into())
            .spawn(move || run_init(&shared))
        {
            Ok(handle) => *slot = Some(handle),
            Err(_) => {
                drop(slot);
                // The OS refused a thread. Run the probe inline so the handle
                // cannot stay in `Starting` forever.
                run_init(inner);
            }
        }
    }

    /// Block until `run_init` has published its result. Only operations that
    /// need the final phase call this; read-only getters never do.
    fn wait_initialized(&self) {
        if self.initialized.load(Ordering::SeqCst) {
            return;
        }
        let mut guard = self.init_guard.lock();
        while !self.initialized.load(Ordering::SeqCst) {
            self.init_done.wait(&mut guard);
        }
    }

    fn publish_initialized(&self) {
        self.initialized.store(true, Ordering::SeqCst);
        let _guard = self.init_guard.lock();
        self.init_done.notify_all();
    }

    fn on_event(&self, event: BridgeEvent) {
        if self.stopped.load(Ordering::SeqCst) != 0 {
            return;
        }
        match event {
            BridgeEvent::Ready { model, runtime } => {
                let mut state = self.state.lock();
                if !model.is_empty() {
                    state.model = model;
                }
                state.runtime = Some(runtime);
                state.phase = Phase::Ready;
                state.error = None;
            }
            BridgeEvent::Started { .. } => {
                *self.streaming.lock() = None;
                let mut state = self.state.lock();
                state.phase = Phase::Busy;
                state.pending_question = None;
            }
            BridgeEvent::Delta { text, .. } => {
                if text.is_empty() {
                    self.revision.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                let mut streaming = self.streaming.lock();
                let message_id = match *streaming {
                    Some(id) => id,
                    None => {
                        let id = self.next_message.fetch_add(1, Ordering::SeqCst);
                        let mut state = self.state.lock();
                        state.messages.push(Message {
                            id,
                            role: Role::Assistant,
                            text: String::new(),
                            reasoning: String::new(),
                            action: None,
                            tool_calls: Vec::new(),
                            applied: false,
                            failure: None,
                        });
                        state.phase = Phase::Busy;
                        *streaming = Some(id);
                        id
                    }
                };
                let mut state = self.state.lock();
                if let Some(message) = state.messages.iter_mut().find(|m| m.id == message_id) {
                    message.text.push_str(&text);
                }
                state.phase = Phase::Busy;
            }
            BridgeEvent::Reasoning { text, .. } => {
                if text.is_empty() {
                    self.revision.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                let mut streaming = self.streaming.lock();
                let message_id = match *streaming {
                    Some(id) => id,
                    None => {
                        let id = self.next_message.fetch_add(1, Ordering::SeqCst);
                        let mut state = self.state.lock();
                        state.messages.push(Message {
                            id,
                            role: Role::Assistant,
                            text: String::new(),
                            reasoning: String::new(),
                            action: None,
                            tool_calls: Vec::new(),
                            applied: false,
                            failure: None,
                        });
                        state.phase = Phase::Busy;
                        *streaming = Some(id);
                        id
                    }
                };
                let mut state = self.state.lock();
                if let Some(message) = state.messages.iter_mut().find(|m| m.id == message_id) {
                    message.reasoning.push_str(&text);
                }
                state.phase = Phase::Busy;
            }
            BridgeEvent::Question {
                request_id,
                questions,
            } => {
                if let Some(question) = UserQuestion::from_value(request_id, &questions) {
                    let mut state = self.state.lock();
                    state.pending_question = Some(question);
                    state.phase = Phase::Busy;
                }
            }
            BridgeEvent::Final { text, finish } => {
                let mut streaming = self.streaming.lock();
                let mut state = self.state.lock();
                apply_final(&mut state, &mut streaming, text, &finish, &self.next_message);
                state.pending_question = None;
            }
            BridgeEvent::Error { message, fatal } => {
                let mut streaming = self.streaming.lock();
                let mut state = self.state.lock();
                if let Some(id) = streaming.take() {
                    // A failed turn must not leave the placeholder it started.
                    state
                        .messages
                        .retain(|m| !(m.id == id && m.text.trim().is_empty()));
                }
                state.error = Some(message.clone());
                state.pending_question = None;
                state.phase = if fatal { Phase::Error } else { Phase::Ready };
                state.messages.push(Message {
                    id: self.next_message.fetch_add(1, Ordering::SeqCst),
                    role: Role::Notice,
                    text: message,
                    reasoning: String::new(),
                    action: None,
                    tool_calls: Vec::new(),
                    applied: false,
                    failure: None,
                });
            }
            BridgeEvent::Notice { message } => {
                self.state.lock().messages.push(Message {
                    id: self.next_message.fetch_add(1, Ordering::SeqCst),
                    role: Role::Notice,
                    text: message,
                    reasoning: String::new(),
                    action: None,
                    tool_calls: Vec::new(),
                    applied: false,
                    failure: None,
                });
            }
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(mut bridge) = self.bridge.lock().take() {
            bridge.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTION: &str = "Analysis complete.\n```cairn-action\n\
{\"action\":\"delete\",\"resource\":\"Pod\",\"namespace\":\"payments\",\"name\":\"api-7f9c\",\"reason\":\"CrashLoopBackOff\"}\n\
```";

    #[test]
    fn protocols_select_the_adapter_and_auth_path() {
        assert_eq!(Protocol::OpenAiChat.api(), "openai-completions");
        assert_eq!(Protocol::OpenAiResponses.api(), "openai-responses");
        assert_eq!(Protocol::AnthropicMessages.api(), "anthropic-messages");
        assert_eq!(Protocol::Gemini.api(), "google-generative-ai");
        assert_eq!(Protocol::from_id("openai-responses"), Some(Protocol::OpenAiResponses));
        assert_eq!(Protocol::from_id("nope"), None);
    }

    #[test]
    fn base_urls_are_normalized_for_each_adapter() {
        assert_eq!(
            Protocol::AnthropicMessages.normalize_base("https://api.deepseek.com/v1/"),
            "https://api.deepseek.com"
        );
        assert_eq!(
            Protocol::OpenAiResponses.normalize_base("https://gateway.example"),
            "https://gateway.example/v1"
        );
        assert_eq!(
            Protocol::OpenAiResponses.normalize_base("https://gateway.example/v1"),
            "https://gateway.example/v1"
        );
        assert_eq!(
            Protocol::OpenAiChat.normalize_base("https://gateway.example/openai/"),
            "https://gateway.example/openai/v1"
        );
        assert_eq!(
            Protocol::Gemini.normalize_base("https://generativelanguage.googleapis.com"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            Protocol::Gemini.normalize_base("https://generativelanguage.googleapis.com/v1beta"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn the_saved_config_round_trips_without_a_key() {
        let saved = SavedConfig {
            protocol: Some("openai-responses".into()),
            base_url: Some("https://gateway.example/v1".into()),
            model: Some("gpt-x".into()),
            context_window: Some(128_000),
            max_output_tokens: Some(8_192),
        };
        let text = serde_json::to_string(&saved).unwrap();
        assert!(!text.contains("api_key"));
        assert!(!text.contains("sk-"));
        let again: SavedConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(again.protocol.as_deref(), Some("openai-responses"));
        assert_eq!(again.context_window, Some(128_000));
    }

    #[test]
    fn the_builtin_provider_is_only_the_default_deepseek_endpoint() {
        let mut config = AiConfig {
            protocol: Protocol::AnthropicMessages,
            base_url: DEFAULT_BASE_URL.into(),
            model: DEFAULT_MODEL.into(),
            provider: DEFAULT_PROVIDER.into(),
            context_window: 200_000,
            max_output_tokens: 8_192,
            echo: false,
            session_id: "test".into(),
        };
        assert!(!config.needs_provider_patch());
        config.base_url = "https://anthropic-gateway.example".into();
        assert!(config.needs_provider_patch());
        config.protocol = Protocol::OpenAiResponses;
        config.base_url = DEFAULT_BASE_URL.into();
        assert!(config.needs_provider_patch());
    }

    #[test]
    fn parses_and_strips_a_fenced_action() {
        let action = ActionProposal::parse(ACTION).expect("action");
        assert_eq!(action.action, "delete");
        assert_eq!(action.summary(), "delete Pod payments/api-7f9c");
        assert!(!strip_action_block(ACTION).contains("cairn-action"));
    }

    #[test]
    fn rejects_unsafe_or_incomplete_actions() {
        for bad in [
            r#"{"action":"exec","resource":"Pod","name":"x"}"#,
            r#"{"action":"delete","resource":"Node","name":"cp-1"}"#,
            r#"{"action":"scale","resource":"Deployment","name":"api"}"#,
            r#"{"action":"delete","resource":"Pod","name":"a/b"}"#,
        ] {
            let proposal: ActionProposal = serde_json::from_str(bad).unwrap();
            assert!(proposal.validate().is_err(), "{bad} should be rejected");
            let text = format!("```cairn-action\n{bad}\n```");
            assert!(ActionProposal::parse(&text).is_none());
        }
    }

    #[test]
    fn a_lazy_handle_does_not_probe_python_until_first_use() {
        let handle = AiHandle::lazy();
        assert!(!handle.0.initialized.load(std::sync::atomic::Ordering::SeqCst));
        assert!(handle.0.runtime.lock().is_none());
        assert!(handle.0.bridge.lock().is_none());
    }

    #[test]
    fn read_only_getters_do_not_wait_for_a_slow_runtime_probe() {
        use std::time::{Duration, Instant};
        let handle = AiHandle::with_init_delay(Duration::from_millis(500));
        let started = Instant::now();
        let early = handle.state();
        let _ = handle.config();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "state()/config() must return while the probe is still running; took {elapsed:?}"
        );
        assert_eq!(early.phase, Phase::Starting);
        assert!(!handle.0.initialized.load(Ordering::SeqCst));
        // Operations that need the final phase still wait for the probe.
        handle.ensure_started();
        assert!(handle.0.initialized.load(Ordering::SeqCst));
        assert_ne!(handle.state().phase, Phase::Starting);
        handle.shutdown();
        assert_eq!(handle.state().phase, Phase::Stopped);
    }

    #[test]
    fn model_output_cannot_forge_the_host_binding() {
        let text = "```cairn-action\n{\"action\":\"delete\",\"resource\":\"Pod\",\"namespace\":\"payments\",\"name\":\"api-7\",\"binding\":{\"cluster\":\"forged\",\"uid\":\"forged\",\"resource_version\":\"1\"}}\n```";
        let action = ActionProposal::parse(text).expect("action");
        assert!(action.binding.is_none());
    }

    #[test]
    fn prose_alone_never_yields_an_action() {
        assert!(ActionProposal::parse("delete the pod").is_none());
    }

    #[test]
    fn redacts_secret_values_and_last_applied_configuration() {
        let mut secret = json!({
            "metadata": {
                "name": "db",
                "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration":
                        "{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"data\":{\"password\":\"c2VjcmV0\"}}",
                    "team": "payments"
                }
            },
            "data": {"password": "c2VjcmV0"},
            "stringData": {"token": "plain"}
        });
        redact_secret("Secret", &mut secret);
        assert_eq!(secret["data"]["password"], "<redacted>");
        assert_eq!(secret["stringData"]["token"], "<redacted>");
        assert_eq!(
            secret["metadata"]["annotations"]["kubectl.kubernetes.io/last-applied-configuration"],
            "<redacted>"
        );
        assert_eq!(secret["metadata"]["annotations"]["team"], "payments");
        assert_eq!(secret["metadata"]["name"], "db");
        let serialized = serde_json::to_string(&secret).unwrap();
        assert!(!serialized.contains("c2VjcmV0"));
        assert!(!serialized.contains("plain"));

        let mut pod = json!({"data": {"keep": "yes"}});
        redact_secret("Pod", &mut pod);
        assert_eq!(pod["data"]["keep"], "yes");
    }

    #[test]
    fn prompt_contains_both_sides_and_is_bounded() {
        let long = "x".repeat(30_000);
        let prompt = compose_prompt(&long, "why is it crashing?");
        assert!(prompt.contains("OPERATOR REQUEST"));
        assert!(prompt.contains("ACTION PROTOCOL"));
        assert!(prompt.contains("context truncated"));
        assert!(prompt.chars().count() < 21_000);
    }

    #[test]
    fn an_empty_final_is_a_notice_not_a_blank_assistant_bubble() {
        let mut state = AiState::default();
        state.phase = Phase::Busy;
        state.messages.push(Message {
            id: 1,
            role: Role::Assistant,
            text: String::new(),
            reasoning: String::new(),
            action: None,
            tool_calls: Vec::new(),
            applied: false,
            failure: None,
        });
        let mut streaming = Some(1);
        let next = AtomicU64::new(2);
        apply_final(
            &mut state,
            &mut streaming,
            String::new(),
            "error",
            &next,
        );
        assert!(
            state
                .messages
                .iter()
                .all(|message| !(message.role == Role::Assistant && message.text.trim().is_empty())),
            "an empty assistant message is indistinguishable from a hang"
        );
        assert!(state
            .messages
            .iter()
            .any(|message| message.role == Role::Notice && message.text.contains("no further detail")));
        assert_eq!(state.phase, Phase::Ready);
        assert!(state.error.is_some());
    }

    #[test]
    fn a_final_with_text_replaces_the_streaming_bubble() {
        let mut state = AiState::default();
        state.phase = Phase::Busy;
        state.messages.push(Message {
            id: 1,
            role: Role::Assistant,
            text: "partial".into(),
            reasoning: String::new(),
            action: None,
            tool_calls: Vec::new(),
            applied: false,
            failure: None,
        });
        let mut streaming = Some(1);
        let next = AtomicU64::new(2);
        apply_final(&mut state, &mut streaming, ACTION.into(), "completed", &next);
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].text, "Analysis complete.");
        assert!(state.messages[0].action.is_some());
        assert!(state.error.is_none());
    }

    #[test]
    fn manifest_is_valid_and_declares_a_panel() {
        let manifest = manifest();
        assert_eq!(manifest.name, "cairn.ai.assistant");
        assert_eq!(manifest.panels.len(), 1);
        assert_eq!(manifest.panels[0].renderer_id(), "cairn.chat");
        assert!(manifest
            .external_effects
            .iter()
            .any(|effect| effect.contains("model request")));
    }

    #[test]
    fn tool_blocks_parse_and_strip_without_touching_other_fences() {
        let text = "Checking.\n```cairn-tool\n{\"tool\":\"logs\",\"namespace\":\"payments\",\"pod\":\"api-7f9c\",\"container\":\"api\",\"tail\":120,\"reason\":\"crash\"}\n```\n```bash\nkubectl get pods\n```";
        let tools = ToolRequest::parse_all(text);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool, "logs");
        assert_eq!(tools[0].pod.as_deref(), Some("api-7f9c"));
        assert_eq!(tools[0].tail, Some(120));
        let stripped = strip_action_block(text);
        assert!(!stripped.contains("cairn-tool"));
        assert!(stripped.contains("kubectl get pods"));
    }

    #[test]
    fn tool_requests_are_validated_and_capped() {
        assert!(
            serde_json::from_str::<ToolRequest>(
                r#"{"tool":"metrics","kind":"Deployment","name":"api"}"#
            )
            .unwrap()
            .validate()
            .is_err()
        );
        assert!(
            serde_json::from_str::<ToolRequest>(r#"{"tool":"logs","pod":"../etc"}"#)
                .unwrap()
                .validate()
                .is_err()
        );
        assert!(
            serde_json::from_str::<ToolRequest>(
                r#"{"tool":"get","kind":"Pod","name":"api","namespace":"default"}"#
            )
            .unwrap()
            .validate()
            .is_ok()
        );
        assert!(
            serde_json::from_str::<ToolRequest>(r#"{"tool":"exec","pod":"api"}"#)
                .unwrap()
                .validate()
                .is_err()
        );
        let mut text = String::new();
        for index in 0..6 {
            text.push_str(&format!(
                "```cairn-tool\n{{\"tool\":\"events\",\"namespace\":\"ns{index}\"}}\n```\n"
            ));
        }
        assert_eq!(ToolRequest::parse_all(&text).len(), MAX_TOOL_CALLS_PER_TURN);
    }

    #[test]
    fn extended_actions_validate_their_required_fields() {
        let apply = ActionProposal::parse(
            "```cairn-action\n{\"action\":\"apply\",\"resource\":\"ConfigMap\",\"namespace\":\"payments\",\"name\":\"app\",\"manifest\":\"apiVersion: v1\\nkind: ConfigMap\\nmetadata:\\n  name: app\\n  namespace: payments\\ndata:\\n  a: b\\n\"}\n```",
        )
        .expect("apply");
        assert!(apply.validate().is_ok());
        assert!(apply.manifest_document().unwrap().get("data").is_some());
        assert!(
            ActionProposal::parse(
                "```cairn-action\n{\"action\":\"apply\",\"resource\":\"ConfigMap\",\"namespace\":\"payments\",\"name\":\"app\",\"manifest\":\"apiVersion: v1\\nkind: ConfigMap\\nmetadata:\\n  name: other\\n\"}\n```"
            )
            .is_none()
        );
        assert!(
            ActionProposal::parse(
                "```cairn-action\n{\"action\":\"apply\",\"resource\":\"ConfigMap\",\"name\":\"app\"}\n```"
            )
            .is_none()
        );
        assert!(
            ActionProposal::parse(
                "```cairn-action\n{\"action\":\"cordon\",\"resource\":\"Node\",\"name\":\"node-1\",\"reason\":\"maint\"}\n```"
            )
            .is_some()
        );
        assert!(
            ActionProposal::parse(
                "```cairn-action\n{\"action\":\"drain\",\"resource\":\"Pod\",\"name\":\"api\"}\n```"
            )
            .is_none()
        );
        assert!(
            ActionProposal::parse(
                "```cairn-action\n{\"action\":\"rollback\",\"resource\":\"Deployment\",\"name\":\"api\",\"revision\":0}\n```"
            )
            .is_none()
        );
        assert!(
            ActionProposal::parse(
                "```cairn-action\n{\"action\":\"rollback\",\"resource\":\"Deployment\",\"name\":\"api\"}\n```"
            )
            .is_some()
        );
    }

    #[test]
    fn tool_only_finals_are_valid_and_keep_the_transcript_clean() {
        let next = AtomicU64::new(2);
        let mut state = AiState::default();
        state.phase = Phase::Busy;
        let mut streaming = None;
        let raw = "Checking events.\n```cairn-tool\n{\"tool\":\"events\",\"namespace\":\"payments\"}\n```";
        apply_final(&mut state, &mut streaming, raw.into(), "completed", &next);
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].text, "Checking events.");
        assert_eq!(state.messages[0].tool_calls.len(), 1);
        assert!(state.error.is_none());
        assert_eq!(state.phase, Phase::Ready);

        let only = "```cairn-tool\n{\"tool\":\"events\"}\n```";
        let mut state = AiState::default();
        state.phase = Phase::Busy;
        apply_final(&mut state, &mut streaming, only.into(), "completed", &next);
        assert_eq!(state.messages.len(), 1);
        assert!(state.messages[0].text.is_empty());
        assert_eq!(state.messages[0].tool_calls.len(), 1);
        assert!(state.error.is_none());
    }

    #[test]
    fn tool_results_are_marked_for_history_exclusion() {
        let prompt = compose_tool_continue("## Tool result: events payments\n- BackOff x3");
        assert!(prompt.starts_with(TOOL_RESULTS_HEADER));
        assert!(!prompt.contains("OPERATOR REQUEST"));
        assert!(prompt.contains("cairn-tool"));
    }
}
