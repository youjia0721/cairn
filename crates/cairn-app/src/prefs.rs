//! Window preferences that outlive a session: which columns a list shows.
//!
//! Why not in the component tree: hiding a column changes nothing in the
//! cluster, so it is not domain state and must not be published into a context
//! where a pane could depend on it. It belongs to the window, like the theme,
//! and survives restarts on the side.
//!
//! Persistence is deliberately best-effort. If the file cannot be written the
//! toggle still works for this run; a read-only profile must not stop the
//! workbench from opening.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Prefs {
    /// Hidden column titles, keyed by resource kind.
    hidden: BTreeMap<String, BTreeSet<String>>,
    /// Prometheus endpoint for the metrics provider; empty means the built-in
    /// metrics-server source stays in charge.
    prometheus_url: Option<String>,
}

static PREFS: OnceLock<Mutex<Prefs>> = OnceLock::new();

fn store() -> &'static Mutex<Prefs> {
    PREFS.get_or_init(|| Mutex::new(load()))
}

/// Where the preferences live. `CAIRN_CONFIG_DIR` pins it, which is what the
/// screenshot script uses so a run cannot disturb the operator's own settings.
fn config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CAIRN_CONFIG_DIR") {
        let dir = PathBuf::from(dir);
        if dir.as_os_str().is_empty() {
            return None;
        }
        return Some(dir.join("ui.json"));
    }
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library").join("Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    base.map(|dir| dir.join("cairn").join("ui.json"))
}

fn decode(text: &str) -> Prefs {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return Prefs::default(),
    };
    let mut prefs = Prefs::default();
    prefs.prometheus_url = value
        .get("prometheus_url")
        .and_then(|url| url.as_str())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    if let Some(columns) = value.get("columns").and_then(|c| c.as_object()) {
        for (kind, titles) in columns {
            let set: BTreeSet<String> = titles
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if !set.is_empty() {
                prefs.hidden.insert(kind.clone(), set);
            }
        }
    }
    prefs
}

fn encode(prefs: &Prefs) -> String {
    let mut columns = serde_json::Map::new();
    for (kind, titles) in &prefs.hidden {
        if titles.is_empty() {
            continue;
        }
        columns.insert(
            kind.clone(),
            serde_json::Value::Array(
                titles
                    .iter()
                    .map(|title| serde_json::Value::String(title.clone()))
                    .collect(),
            ),
        );
    }
    let mut document = serde_json::Map::new();
    document.insert(
        "columns".into(),
        serde_json::Value::Object(columns),
    );
    if let Some(url) = &prefs.prometheus_url {
        document.insert(
            "prometheus_url".into(),
            serde_json::Value::String(url.clone()),
        );
    }
    serde_json::Value::Object(document).to_string()
}

fn load() -> Prefs {
    let Some(path) = config_path() else {
        return Prefs::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => decode(&text),
        Err(_) => Prefs::default(),
    }
}

fn save(prefs: &Prefs) {
    let Some(path) = config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, encode(prefs));
}

/// The Prometheus endpoint the operator configured, if any.
pub fn prometheus_url() -> Option<String> {
    store()
        .lock()
        .ok()
        .and_then(|prefs| prefs.prometheus_url.clone())
}

pub fn set_prometheus_url(url: Option<String>) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.prometheus_url = url
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty());
    save(&prefs);
}

/// The columns the operator has hidden for this kind.
pub fn hidden_columns(kind: &str) -> BTreeSet<String> {
    store()
        .lock()
        .map(|prefs| prefs.hidden.get(kind).cloned().unwrap_or_default())
        .unwrap_or_default()
}

pub fn set_column_hidden(kind: &str, title: &str, hidden: bool) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    let entry = prefs.hidden.entry(kind.to_string()).or_default();
    if hidden {
        entry.insert(title.to_string());
    } else {
        entry.remove(title);
    }
    if entry.is_empty() {
        prefs.hidden.remove(kind);
    }
    save(&prefs);
}

pub fn reset_columns(kind: &str) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.hidden.remove(kind);
    save(&prefs);
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn preferences_round_trip() {
        let prefs = decode(
            r#"{"columns":{"Deployment":["Labels","Images"]},"prometheus_url":"http://localhost:9090"}"#,
        );
        assert_eq!(
            prefs.prometheus_url.as_deref(),
            Some("http://localhost:9090")
        );
        assert_eq!(
            prefs.hidden.get("Deployment").map(|set| set.len()),
            Some(2)
        );
        let text = encode(&prefs);
        let again = decode(&text);
        assert_eq!(
            again.hidden.get("Deployment"),
            prefs.hidden.get("Deployment")
        );
    }

    #[test]
    fn a_broken_or_foreign_file_degrades_to_defaults() {
        assert!(decode("not json").hidden.is_empty());
        assert!(decode(r#"{"windows":{"x":1}}"#).hidden.is_empty());
        assert!(decode(r#"{"columns":{"Pod":"nope"}}"#).hidden.is_empty());
    }
}
