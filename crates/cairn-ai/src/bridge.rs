//! The DSH subprocess.
//!
//! The official Python SDK is the supported entry point: it launches the native
//! `dsh` runtime and speaks newline-delimited JSON-RPC over stdio. We keep that
//! process at arm's length instead of linking a Python runtime into the IDE:
//!
//! ```text
//! Cairn fiber ──stdio JSON lines──> python dsh_bridge.py ──SDK──> dsh
//! ```
//!
//! `Bridge` owns the child. Dropping it kills the child and joins the reader
//! threads, which is what makes the component's `on_dispose` a real inverse.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::AiConfig;
use crate::runtime;
use crate::script::BRIDGE_SCRIPT;

/// Events the Python sidecar emits. Everything is plain JSON so the same
/// protocol can later be carried over a pipe or socket without a Rust ABI.
#[derive(Clone, Debug)]
pub enum BridgeEvent {
    Ready { model: String, runtime: String },
    Started { id: u64 },
    Delta { id: u64, text: String },
    Reasoning { id: u64, text: String },
    Final { text: String, finish: String },
    /// The runtime is blocked on `ask_user_question`; the UI answers with
    /// `AiHandle::answer` and the turn continues.
    Question {
        request_id: String,
        questions: Value,
    },
    Error { message: String, fatal: bool },
    Notice { message: String },
}

impl BridgeEvent {
    pub fn parse(line: &str) -> Option<BridgeEvent> {
        let value: Value = serde_json::from_str(line).ok()?;
        let event = value.get("event")?.as_str()?;
        match event {
            "ready" => {
                let model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let python = value
                    .get("python")
                    .and_then(Value::as_str)
                    .unwrap_or("python");
                let sdk = value.get("sdk").and_then(Value::as_str).unwrap_or("dsh");
                Some(BridgeEvent::Ready {
                    model,
                    runtime: format!("{sdk} · {python}"),
                })
            }
            "started" => Some(BridgeEvent::Started {
                id: value.get("id").and_then(Value::as_u64).unwrap_or(0),
            }),
            "delta" => Some(BridgeEvent::Delta {
                id: value.get("id").and_then(Value::as_u64).unwrap_or(0),
                text: value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }),
            "reasoning" => Some(BridgeEvent::Reasoning {
                id: value.get("id").and_then(Value::as_u64).unwrap_or(0),
                text: value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }),
            "question" => Some(BridgeEvent::Question {
                request_id: value
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                questions: value.get("questions").cloned().unwrap_or(Value::Null),
            }),
            "final" => Some(BridgeEvent::Final {
                text: value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                finish: value
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
                    .to_string(),
            }),
            "error" => Some(BridgeEvent::Error {
                message: value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("DSH bridge error")
                    .to_string(),
                fatal: value.get("fatal").and_then(Value::as_bool).unwrap_or(false),
            }),
            "notice" => Some(BridgeEvent::Notice {
                message: value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }),
            _ => None,
        }
    }
}

/// YAML accepts JSON string literals, which is the simplest way to quote a URL
/// or model id that may contain `:` or `#`.
fn yaml_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// The overlay that defines `cairn-gateway` for the selected protocol.
///
/// `deepseek-official` is built in and reads `DEEPSEEK_BASE_URL`; the other
/// protocols need a provider entry from `@deepseek-ai/dsh-llm-pi-ai`. The file
/// is rewritten on every start so a reconfigure cannot leave a stale endpoint.
fn provider_patch_text(config: &AiConfig) -> String {
    let model = yaml_quote(&config.model);
    format!(
        "- id: llm-pi-ai\n\
         \x20 config:\n\
         \x20   providers:\n\
         \x20     cairn-gateway:\n\
         \x20       displayName: \"Cairn gateway\"\n\
         \x20       api: {}\n\
         \x20       baseURL: {}\n\
         \x20       apiKeyEnv: DEEPSEEK_API_KEY\n\
         \x20       models:\n\
         \x20         - id: {}\n\
         \x20           name: {}\n\
         \x20           contextWindow: {}\n\
         \x20           maxTokens: {}\n",
        config.protocol.api(),
        yaml_quote(&config.base_url),
        model,
        model,
        config.context_window,
        config.max_output_tokens,
    )
}

fn provider_patch(config: &AiConfig) -> Option<std::path::PathBuf> {
    if !config.needs_provider_patch() {
        return None;
    }
    let dir = runtime::ai_root();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("provider.yaml");
    std::fs::write(&path, provider_patch_text(config)).ok()?;
    Some(path)
}

pub(crate) struct Bridge {
    child: Child,
    stdin: ChildStdin,
    reader: Option<std::thread::JoinHandle<()>>,
    stderr: Option<std::thread::JoinHandle<()>>,
    events: Option<std::thread::JoinHandle<()>>,
    #[allow(dead_code)]
    diagnostic: Arc<Mutex<Vec<String>>>,
}

impl Bridge {
    pub(crate) fn start(
        config: &AiConfig,
        program: &std::path::Path,
        api_key: Option<String>,
        on_event: impl Fn(BridgeEvent) + Send + Sync + 'static,
    ) -> Result<Bridge, String> {
        let dir = runtime::ai_root();
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        let script = dir.join("dsh_bridge.py");
        std::fs::write(&script, BRIDGE_SCRIPT)
            .map_err(|error| format!("cannot write {}: {error}", script.display()))?;

        let dsh_home = dir.join("dsh-home");
        let workspace = dir.join("workspace");
        for path in [&dsh_home, &workspace] {
            std::fs::create_dir_all(path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        }
        let patch = provider_patch(config);

        let mut command = Command::new(program);
        command
            .arg(&script)
            .current_dir(&dir)
            .env("CAIRN_DSH_HOME", &dsh_home)
            .env("CAIRN_AI_WORKSPACE", &workspace)
            .env("CAIRN_AI_ECHO", if config.echo { "1" } else { "0" })
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The sidecar must not flash a console window when Cairn is launched
        // from Explorer. CREATE_NO_WINDOW is ignored by the Python child itself,
        // but it applies to the console it would otherwise allocate.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }

        let mut child = command
            .spawn()
            .map_err(|error| format!("cannot start Python ({}): {error}", program.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Python sidecar has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Python sidecar has no stdout".to_string())?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "Python sidecar has no stderr".to_string())?;

        let diagnostic = Arc::new(Mutex::new(Vec::new()));
        let diagnostic_for_thread = diagnostic.clone();
        let stderr = std::thread::Builder::new()
            .name("cairn-ai-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
                    let mut lines = diagnostic_for_thread.lock();
                    if lines.len() >= 40 {
                        lines.remove(0);
                    }
                    lines.push(line);
                }
            })
            .map_err(|error| format!("cannot start stderr reader: {error}"))?;

        let (tx, rx) = mpsc::channel::<BridgeEvent>();
        let on_event = Arc::new(on_event);
        let reader = std::thread::Builder::new()
            .name("cairn-ai-reader".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(event) = BridgeEvent::parse(&line) {
                        let _ = tx.send(event);
                    }
                }
                let _ = tx.send(BridgeEvent::Error {
                    message: "DSH bridge closed".into(),
                    fatal: true,
                });
            })
            .map_err(|error| format!("cannot start stdout reader: {error}"))?;

        // Deliver events on their own thread, so a slow UI can never block the
        // pipe and deadlock the sidecar.
        let events = std::thread::Builder::new()
            .name("cairn-ai-events".into())
            .spawn(move || {
                for event in rx {
                    on_event(event);
                }
            })
            .map_err(|error| format!("cannot start event thread: {error}"))?;

        let mut bridge = Bridge {
            child,
            stdin,
            reader: Some(reader),
            stderr: Some(stderr),
            events: Some(events),
            diagnostic,
        };
        bridge
            .send(&json!({
                "op": "configure",
                "api_key": api_key,
                "protocol": config.protocol.id(),
                "base_url": config.base_url,
                "model": config.model,
                "provider": config.provider,
                "context_window": config.context_window,
                "max_output_tokens": config.max_output_tokens,
                "patch": patch.as_ref().map(|path| path.display().to_string()),
                "session_id": config.session_id,
            }))
            .map_err(|error| {
                bridge.shutdown();
                format!("cannot configure DSH: {error}")
            })?;
        Ok(bridge)
    }

    pub(crate) fn send(&mut self, value: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(value).map_err(|error| error.to_string())?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|error| error.to_string())
    }

    #[allow(dead_code)]
    pub(crate) fn stderr_tail(&self) -> String {
        self.diagnostic
            .lock()
            .iter()
            .rev()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ")
    }

    pub(crate) fn shutdown(&mut self) {
        let _ = self.send(&json!({"op": "shutdown"}));
        // Do not wait for a graceful close: `on_dispose` must not block. DSH
        // persists its session log as it goes, and a killed sidecar is a clean
        // process-level inverse (the next start resumes the same session id).
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.reader.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.events.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn parses_all_wire_events() {
        let ready = BridgeEvent::parse(r#"{"event":"ready","model":"deepseek-v4-flash","python":"3.13.1","sdk":"sdk-0.2.2"}"#)
            .unwrap();
        match ready {
            BridgeEvent::Ready { model, runtime } => {
                assert_eq!(model, "deepseek-v4-flash");
                assert!(runtime.contains("sdk-0.2.2"));
            }
            _ => panic!("wrong event"),
        }
        assert!(matches!(
            BridgeEvent::parse(r#"{"event":"started","id":7}"#),
            Some(BridgeEvent::Started { id: 7 })
        ));
        assert!(matches!(
            BridgeEvent::parse(r#"{"event":"delta","id":7,"text":"tok"}"#),
            Some(BridgeEvent::Delta { id: 7, ref text }) if text == "tok"
        ));
        assert!(matches!(
            BridgeEvent::parse(r#"{"event":"reasoning","id":7,"text":"thinking"}"#),
            Some(BridgeEvent::Reasoning { id: 7, ref text }) if text == "thinking"
        ));
        assert!(matches!(
            BridgeEvent::parse(r#"{"event":"final","id":7,"text":"ok","finish_reason":"completed"}"#),
            Some(BridgeEvent::Final { .. })
        ));
        assert!(matches!(
            BridgeEvent::parse(r#"{"event":"error","message":"no key","fatal":true}"#),
            Some(BridgeEvent::Error { fatal: true, .. })
        ));
        assert!(BridgeEvent::parse("not json").is_none());
        assert!(BridgeEvent::parse(r#"{"event":"unknown"}"#).is_none());
    }

    #[test]
    fn a_non_anthropic_protocol_gets_a_provider_overlay() {
        let config = AiConfig {
            protocol: crate::Protocol::OpenAiResponses,
            base_url: "https://gateway.example/v1".into(),
            model: "gpt-x".into(),
            provider: "cairn-gateway".into(),
            context_window: 128_000,
            max_output_tokens: 4_096,
            echo: false,
            session_id: "test".into(),
        };
        assert!(config.needs_provider_patch());
        let patch = provider_patch_text(&config);
        assert!(patch.contains("api: openai-responses"));
        assert!(patch.contains("baseURL: \"https://gateway.example/v1\""));
        assert!(patch.contains("contextWindow: 128000"));
        assert!(patch.contains("maxTokens: 4096"));
    }

    #[test]
    fn echo_sidecar_round_trips_a_prompt() {
        let Some(runtime) = runtime::find_ready() else {
            // The sidecar is optional for the rest of the test suite; this test
            // is the only place it is exercised.
            return;
        };
        let python = runtime.python.clone();
        let config = AiConfig {
            protocol: crate::Protocol::AnthropicMessages,
            base_url: crate::DEFAULT_BASE_URL.into(),
            model: "echo".into(),
            provider: crate::DEFAULT_PROVIDER.into(),
            context_window: 200_000,
            max_output_tokens: 8_192,
            echo: true,
            session_id: "test-session".into(),
        };
        let (tx, rx) = mpsc::channel();
        let mut bridge = Bridge::start(&config, &python, None, move |event| {
            let _ = tx.send(event);
        })
        .expect("sidecar starts");

        let ready = wait_for(&rx, Duration::from_secs(15), |event| {
            matches!(event, BridgeEvent::Ready { .. })
        });
        match ready {
            BridgeEvent::Ready { model, .. } => assert_eq!(model, "echo (offline)"),
            _ => unreachable!(),
        }

        bridge
            .send(&json!({"op": "prompt", "id": 1, "text": "hello"}))
            .unwrap();
        let mut saw_delta = false;
        let mut saw_reasoning = false;
        let final_event = wait_for(&rx, Duration::from_secs(15), |event| {
            if matches!(event, BridgeEvent::Delta { .. }) {
                saw_delta = true;
            }
            if matches!(event, BridgeEvent::Reasoning { .. }) {
                saw_reasoning = true;
            }
            matches!(event, BridgeEvent::Final { .. })
        });
        assert!(saw_delta, "echo mode must exercise the delta path");
        assert!(
            saw_reasoning,
            "echo mode must exercise the streamed reasoning path"
        );
        match final_event {
            BridgeEvent::Final { text, .. } => assert!(text.contains("Offline echo")),
            _ => unreachable!(),
        }
        bridge.shutdown();
    }

    fn wait_for(
        rx: &mpsc::Receiver<BridgeEvent>,
        timeout: Duration,
        mut predicate: impl FnMut(&BridgeEvent) -> bool,
    ) -> BridgeEvent {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for sidecar event");
            match rx.recv_timeout(left) {
                Ok(event) if predicate(&event) => return event,
                Ok(_) => {}
                Err(error) => panic!("sidecar event channel closed: {error}"),
            }
        }
    }
}
