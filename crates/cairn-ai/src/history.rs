//! Past DSH sessions, read straight from the SDK's session log.
//!
//! DSH persists each session under its home as
//! `sessions/<project>/<session id>/session.v4.jsonl.zstd`: a zstd-compressed
//! newline-delimited event log. The public SDK can resume a session id but
//! does not list or replay the transcript, so the panel reads the files.
//!
//! The log is an internal format: unknown event types are ignored and a
//! missing field never fails the parse. Only the two events that make up the
//! visible conversation are interpreted:
//! - `user/message` whose text contains the operator-request section written
//!   by [`crate::compose_prompt`], and
//! - `assistant/message` whose content blocks are text and reasoning.
//!
//! Everything is bounded: a session file larger than [`MAX_SESSION_FILE_BYTES`]
//! (compressed) or expanding past [`MAX_SESSION_DECODED_BYTES`] is refused, so
//! a huge tool-output log cannot stall the UI thread.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::{Message, Role};

/// Refuse compressed session logs above this size.
pub const MAX_SESSION_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Refuse logs that decompress past this many bytes.
pub const MAX_SESSION_DECODED_BYTES: usize = 24 * 1024 * 1024;
/// The listing only needs the header and the first prompt.
const SUMMARY_DECODED_BYTES: usize = 256 * 1024;

const PROMPT_MARKER: &str = "=== OPERATOR REQUEST ===";
const PROMPT_END: &str = "=== ACTION PROTOCOL ===";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    /// Session id, which is also its directory name and resume handle.
    pub id: String,
    /// First line of the first operator prompt, truncated.
    pub title: String,
    /// File modification time in milliseconds since the Unix epoch.
    pub updated_at: u64,
    /// Number of operator prompts in the session.
    pub prompts: usize,
}

pub fn sessions_dir() -> PathBuf {
    crate::runtime::ai_root()
        .join("dsh-home")
        .join("sessions")
}

/// All Cairn sessions that contain at least one operator prompt, newest first.
pub fn list_sessions() -> Vec<SessionSummary> {
    let root = sessions_dir();
    let Ok(projects) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for project in projects.flatten() {
        let Ok(entries) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path().join("session.v4.jsonl.zstd");
            if !path.is_file() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            if !is_safe_id(&id) {
                continue;
            }
            let updated_at = updated_ms(&path);
            let Ok(text) = decode_log(&path, SUMMARY_DECODED_BYTES) else {
                continue;
            };
            if let Some(mut summary) = summarize(&id, &text) {
                summary.updated_at = updated_at;
                sessions.push(summary);
            }
        }
    }
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    sessions
}

/// Parse one session file into the messages the assistant dock renders. Ids
/// are left at zero; the handle assigns fresh ones when installing them.
pub fn load_session(id: &str) -> Result<Vec<Message>, String> {
    if !is_safe_id(id) {
        return Err("that session id is not valid".into());
    }
    let path = find_session_path(id).ok_or_else(|| format!("session `{id}` was not found"))?;
    let text = decode_log(&path, MAX_SESSION_DECODED_BYTES)?;
    let messages = parse_messages(&text);
    if messages.is_empty() {
        return Err("this session has no messages to show".into());
    }
    Ok(messages)
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains(['/', '\\'])
        && !id.contains("..")
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn find_session_path(id: &str) -> Option<PathBuf> {
    let root = sessions_dir();
    for project in std::fs::read_dir(&root).ok()?.flatten() {
        let candidate = project.path().join(id).join("session.v4.jsonl.zstd");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn updated_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Decompress at most `limit` bytes of the zstd-compressed log.
fn decode_log(path: &Path, limit: usize) -> Result<String, String> {
    let metadata = std::fs::metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if metadata.len() > MAX_SESSION_FILE_BYTES {
        return Err(format!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_SESSION_FILE_BYTES / (1024 * 1024)
        ));
    }
    let raw = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    decode_bytes(&raw, limit)
}

fn decode_bytes(raw: &[u8], limit: usize) -> Result<String, String> {
    // DSH appends one zstd frame per flush, so a session log is a sequence
    // of concatenated frames rather than a single archive. `StreamingDecoder`
    // stops at the end of the first frame; decode frame by frame, watching how
    // much of the input it consumed. An incomplete trailing frame in a live
    // session keeps the already decoded prefix.
    let mut remaining: &[u8] = raw;
    let mut output = Vec::new();
    while !remaining.is_empty() && output.len() <= limit {
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(remaining).map_err(|error| {
            if output.is_empty() {
                format!("not a zstd session log: {error}")
            } else {
                format!("bad trailing zstd frame: {error}")
            }
        })?;
        let mut chunk = Vec::new();
        let budget = (limit + 1 - output.len()) as u64;
        let read = decoder
            .by_ref()
            .take(budget)
            .read_to_end(&mut chunk)
            .map_err(|error| format!("cannot decompress the session log: {error}"));
        let left = decoder.get_ref().len();
        match read {
            Ok(_) => {}
            Err(error) if output.is_empty() => return Err(error),
            Err(_) => break,
        }
        output.extend_from_slice(&chunk);
        if output.len() > limit {
            output.truncate(limit);
            break;
        }
        if left == 0 || left >= remaining.len() {
            break;
        }
        remaining = &remaining[remaining.len() - left..];
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn summarize(id: &str, text: &str) -> Option<SessionSummary> {
    let mut title: Option<String> = None;
    let mut prompts = 0usize;
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("user/message") {
            continue;
        }
        let content = content_text(event.pointer("/data/content"));
        let Some(question) = operator_request(&content) else {
            continue;
        };
        prompts += 1;
        if title.is_none() {
            title = Some(short_title(&question));
        }
    }
    if prompts == 0 {
        return None;
    }
    Some(SessionSummary {
        id: id.to_string(),
        title: title.unwrap_or_else(|| id.to_string()),
        updated_at: 0,
        prompts,
    })
}

fn parse_messages(text: &str) -> Vec<Message> {
    let mut messages = Vec::new();
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("user/message") => {
                let content = content_text(event.pointer("/data/content"));
                if let Some(question) = operator_request(&content) {
                    messages.push(plain(Role::User, question, String::new()));
                }
            }
            Some("assistant/message") => {
                let (text, reasoning) = assistant_blocks(event.pointer("/data/message/content"));
                let text = crate::strip_action_block(&text);
                if !text.trim().is_empty() || !reasoning.trim().is_empty() {
                    messages.push(plain(Role::Assistant, text, reasoning));
                }
            }
            _ => {}
        }
    }
    messages
}

fn plain(role: Role, text: String, reasoning: String) -> Message {
    Message {
        id: 0,
        role,
        text,
        reasoning,
        action: None,
        tool_calls: Vec::new(),
        applied: false,
        failure: None,
    }
}

/// Join the text blocks of a message `content` value (string or block list).
fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn operator_request(text: &str) -> Option<String> {
    let start = text.find(PROMPT_MARKER)? + PROMPT_MARKER.len();
    let rest = &text[start..];
    let end = rest
        .find(PROMPT_END)
        .map(|index| {
            let before = &rest[..index];
            if before.ends_with("\n\n") {
                before.len() - 2
            } else {
                before.len()
            }
        })
        .unwrap_or(rest.len());
    let question = rest[..end].trim();
    if question.is_empty() {
        None
    } else {
        Some(question.to_string())
    }
}

fn assistant_blocks(content: Option<&Value>) -> (String, String) {
    let mut text = String::new();
    let mut reasoning = String::new();
    let blocks = match content {
        Some(Value::String(value)) => {
            return (value.clone(), String::new());
        }
        Some(Value::Array(blocks)) => blocks,
        _ => return (text, reasoning),
    };
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let piece = block
            .get("text")
            .or_else(|| block.get("thinking"))
            .or_else(|| block.get("reasoning"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind.contains("reason") || kind.contains("think") {
            if !reasoning.is_empty() && !reasoning.ends_with('\n') {
                reasoning.push('\n');
            }
            reasoning.push_str(piece);
        } else if kind == "text" {
            text.push_str(piece);
        }
    }
    (text, reasoning)
}

fn short_title(question: &str) -> String {
    let line = question
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(question);
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 60 {
        collapsed
    } else {
        let mut cut: String = collapsed.chars().take(59).collect();
        cut.push('…');
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG_LINES: &str = r#"{"type":"session","version":4,"id":"cairn-test-1","createdAt":1}
{"type":"user/message","data":{"content":[{"type":"text","text":"<system-reminder>\ninternal"}]}}
{"type":"user/message","data":{"content":[{"type":"text","text":"You are Cairn's Kubernetes assistant.\n\n=== CLUSTER CONTEXT ===\nCluster `demo`\n\n=== OPERATOR REQUEST ===\nWhy is pod api-0 restarting?\n\n=== ACTION PROTOCOL ===\nsomething"}]}}
{"type":"assistant/message","data":{"message":{"role":"assistant","content":[{"type":"reasoning","text":"Check the pod events first."},{"type":"text","text":"The pod restarts because of a failing liveness probe.\n\n```cairn-action\n{\"action\":\"restart\",\"resource\":\"Pod\",\"name\":\"api-0\"}\n```"}]}}}
{"type":"user/message","data":{"content":[{"type":"text","text":"=== OPERATOR REQUEST ===\nRestart it\n\n=== ACTION PROTOCOL ==="}]}}
{"type":"assistant/message","data":{"message":{"role":"assistant","content":[{"type":"text","text":"Confirm the restart card to proceed."}]}}}
{"type":"turn/end","data":{"reason":{"kind":"completed"}}}
"#;

    #[test]
    fn summary_uses_the_first_operator_request() {
        let summary = summarize("cairn-test-1", LOG_LINES).expect("summary");
        assert_eq!(summary.id, "cairn-test-1");
        assert_eq!(summary.title, "Why is pod api-0 restarting?");
        assert_eq!(summary.prompts, 2);
    }

    #[test]
    fn missing_operator_prompt_is_not_listed() {
        let only_system = r#"{"type":"user/message","data":{"content":[{"type":"text","text":"hello"}]}}"#;
        assert!(summarize("cairn-empty", only_system).is_none());
    }

    #[test]
    fn messages_keep_prompt_answer_and_reasoning_and_strip_actions() {
        let messages = parse_messages(LOG_LINES);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[0].text, "Why is pod api-0 restarting?");
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].reasoning, "Check the pod events first.");
        assert!(messages[1].text.contains("liveness probe"));
        assert!(!messages[1].text.contains("cairn-action"));
        assert!(messages[1].action.is_none());
        assert_eq!(messages[2].text, "Restart it");
        assert_eq!(messages[3].text, "Confirm the restart card to proceed.");
    }

    #[test]
    fn session_ids_cannot_escape_the_sessions_directory() {
        assert!(is_safe_id("cairn-123-456"));
        assert!(!is_safe_id("../secret"));
        assert!(!is_safe_id("a/b"));
        assert!(!is_safe_id(""));
    }

    #[test]
    fn zstd_fixture_decodes_into_the_same_transcript() {
        let raw = include_bytes!("../tests/fixtures/dsh_session_v4.jsonl.zst");
        let text = decode_bytes(raw, MAX_SESSION_DECODED_BYTES).expect("decode fixture");
        assert_eq!(parse_messages(&text).len(), 4);
        let summary = summarize("cairn-fixture", &text).expect("fixture summary");
        assert_eq!(summary.title, "Why is pod api-0 restarting?");
        assert_eq!(summary.prompts, 2);
    }

    #[test]
    fn bounded_decode_truncates_long_logs() {
        let raw = include_bytes!("../tests/fixtures/dsh_session_v4.jsonl.zst");
        let text = decode_bytes(raw, 40).expect("decode bounded");
        assert_eq!(text.len(), 40);
    }

    #[test]
    fn concatenated_zstd_frames_are_all_decoded() {
        let raw = include_bytes!("../tests/fixtures/dsh_session_v4.jsonl.zst");
        let mut joined = raw.to_vec();
        joined.extend_from_slice(raw);
        let text = decode_bytes(&joined, MAX_SESSION_DECODED_BYTES).expect("decode two frames");
        assert_eq!(text.matches("=== OPERATOR REQUEST ===").count(), 4);
        assert!(summarize("cairn-two-frames", &text).is_some());
    }
}
