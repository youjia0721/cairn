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

struct Prefs {
    /// Hidden column titles, keyed by resource kind.
    hidden: BTreeMap<String, BTreeSet<String>>,
    /// Operator-resized column widths, keyed by kind then column title.
    column_widths: BTreeMap<String, BTreeMap<String, f32>>,
    /// Prometheus endpoint for the metrics provider; empty means discovery or
    /// the built-in metrics-server source, depending on `prometheus_auto`.
    prometheus_url: Option<String>,
    /// Look for a Prometheus service in the cluster when no URL is configured.
    prometheus_auto: bool,
    /// Extra kubeconfig files the operator named in Settings, in discovery
    /// order. Paths are kept verbatim so a relative path means the same thing
    /// it did when it was added.
    kubeconfig_files: Vec<String>,
    /// Extra kubeconfig folders scanned for parseable kubeconfig files.
    kubeconfig_dirs: Vec<String>,
    /// Per-cluster overrides keyed by kubeconfig context name (or
    /// `cairn-demo` for the simulator).
    cluster_prefs: BTreeMap<String, ClusterPrefs>,
    /// Extension panels pinned to the hotbar, keyed `extension/panel`.
    pinned: BTreeSet<String>,
    /// Width of the detail drawer in logical pixels; 0 means half the content area.
    detail_width: f32,
    ai_width: f32,
    /// Operator UI scale multiplier; 0 means automatic, based on the window size.
    ui_scale: f32,
    /// Short display names for kubeconfig contexts, keyed by context name.
    cluster_aliases: BTreeMap<String, String>,
    /// Whether the resource rail shows labels next to icons.
    rail_expanded: bool,
    /// Default image for ephemeral debug containers.
    debug_image: String,
    /// Default image for node-shell pods.
    node_shell_image: String,
    /// Release channel the in-app update check watches: `stable` or `beta`.
    update_channel: String,
    /// Whether the update check runs once shortly after startup.
    update_check_on_startup: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            hidden: BTreeMap::new(),
            column_widths: BTreeMap::new(),
            prometheus_url: None,
            // Automatic discovery is the useful default: without a configured
            // URL, a cluster running the Prometheus Operator should just work.
            prometheus_auto: true,
            kubeconfig_files: Vec::new(),
            kubeconfig_dirs: Vec::new(),
            cluster_prefs: BTreeMap::new(),
            pinned: BTreeSet::new(),
            detail_width: DEFAULT_DETAIL_WIDTH,
            ai_width: DEFAULT_AI_WIDTH,
            ui_scale: 0.0,
            cluster_aliases: BTreeMap::new(),
            rail_expanded: true,
            debug_image: crate::prefs::DEFAULT_DEBUG_IMAGE.to_string(),
            node_shell_image: crate::prefs::DEFAULT_NODE_SHELL_IMAGE.to_string(),
            update_channel: "stable".to_string(),
            update_check_on_startup: true,
        }
    }
}

/// Default image prefilled in the ephemeral debug prompt.
pub const DEFAULT_DEBUG_IMAGE: &str = "busybox:1.36";

/// Default image for node-shell pods.
pub const DEFAULT_NODE_SHELL_IMAGE: &str = "nicolaka/netshoot:latest";

/// Zero means "use half of the content area"; the drawer can then be dragged
/// from half to the full width of its parent.
pub const DEFAULT_DETAIL_WIDTH: f32 = 0.0;
pub const MAX_DETAIL_WIDTH: f32 = 4096.0;
/// The AI dock's default width and floor. Below the floor the composer wraps
/// into unreadable fragments; above 720 the table disappears.
pub const DEFAULT_AI_WIDTH: f32 = 420.0;
pub const MIN_AI_WIDTH: f32 = 300.0;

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
    prefs.prometheus_auto = value
        .get("prometheus_auto")
        .and_then(|auto| auto.as_bool())
        .unwrap_or(true);
    prefs.kubeconfig_files = value
        .get("kubeconfig_files")
        .and_then(|files| files.as_array())
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.as_str())
                .map(str::trim)
                .filter(|file| !file.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    prefs.kubeconfig_dirs = value
        .get("kubeconfig_dirs")
        .and_then(|dirs| dirs.as_array())
        .map(|dirs| {
            dirs.iter()
                .filter_map(|dir| dir.as_str())
                .map(str::trim)
                .filter(|dir| !dir.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(clusters) = value.get("cluster_prefs").and_then(|c| c.as_object()) {
        for (context, entry) in clusters {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            let field = |name: &str| {
                entry
                    .get(name)
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            let prefs_for = ClusterPrefs {
                color: field("color").filter(|token| {
                    cairn_ui::theme::CLUSTER_COLOR_TOKENS.contains(&token.as_str())
                }),
                default_namespace: field("default_namespace"),
                debug_image: field("debug_image"),
                node_shell_image: field("node_shell_image"),
                kubectl_path: field("kubectl_path"),
            };
            if prefs_for != ClusterPrefs::default() {
                prefs.cluster_prefs.insert(context.clone(), prefs_for);
            }
        }
    }
    prefs.detail_width = value
        .get("detail_width")
        .and_then(|width| width.as_f64())
        .map(|width| (width as f32).clamp(0.0, MAX_DETAIL_WIDTH))
        .unwrap_or(DEFAULT_DETAIL_WIDTH);
    prefs.ai_width = value
        .get("ai_width")
        .and_then(|width| width.as_f64())
        .map(|width| (width as f32).clamp(MIN_AI_WIDTH, 720.0))
        .unwrap_or(DEFAULT_AI_WIDTH);
    prefs.ui_scale = value
        .get("ui_scale")
        .and_then(|scale| scale.as_f64())
        .map(|scale| {
            let scale = scale as f32;
            if scale <= 0.0 {
                0.0
            } else {
                scale.clamp(0.75, 2.0)
            }
        })
        .unwrap_or(0.0);
    prefs.rail_expanded = value
        .get("rail_expanded")
        .and_then(|expanded| expanded.as_bool())
        .unwrap_or(true);
    prefs.debug_image = value
        .get("debug_image")
        .and_then(|image| image.as_str())
        .map(str::trim)
        .filter(|image| !image.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_DEBUG_IMAGE.to_string());
    prefs.node_shell_image = value
        .get("node_shell_image")
        .and_then(|image| image.as_str())
        .map(str::trim)
        .filter(|image| !image.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_NODE_SHELL_IMAGE.to_string());
    prefs.update_channel = value
        .get("update_channel")
        .and_then(|channel| channel.as_str())
        .map(|channel| {
            if channel.eq_ignore_ascii_case("beta") {
                "beta".to_string()
            } else {
                "stable".to_string()
            }
        })
        .unwrap_or_else(|| "stable".to_string());
    prefs.update_check_on_startup = value
        .get("update_check_on_startup")
        .and_then(|check| check.as_bool())
        .unwrap_or(true);
    if let Some(aliases) = value.get("cluster_aliases").and_then(|a| a.as_object()) {
        for (context, alias) in aliases {
            if let Some(alias) = alias.as_str().map(str::trim).filter(|a| !a.is_empty()) {
                prefs.cluster_aliases.insert(context.clone(), alias.to_string());
            }
        }
    }
    prefs.pinned = value
        .get("pinned")
        .and_then(|pinned| pinned.as_array())
        .map(|pinned| {
            pinned
                .iter()
                .filter_map(|panel| panel.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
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
    if let Some(widths) = value.get("column_widths").and_then(|w| w.as_object()) {
        for (kind, columns) in widths {
            let Some(columns) = columns.as_object() else {
                continue;
            };
            let widths: BTreeMap<String, f32> = columns
                .iter()
                .filter_map(|(title, width)| {
                    width
                        .as_f64()
                        .map(|width| (title.clone(), (width as f32).clamp(48.0, 560.0)))
                })
                .collect();
            if !widths.is_empty() {
                prefs.column_widths.insert(kind.clone(), widths);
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
    let mut widths = serde_json::Map::new();
    for (kind, columns) in &prefs.column_widths {
        let mut entry = serde_json::Map::new();
        for (title, width) in columns {
            entry.insert(title.clone(), serde_json::json!(width));
        }
        widths.insert(kind.clone(), serde_json::Value::Object(entry));
    }
    document.insert(
        "column_widths".into(),
        serde_json::Value::Object(widths),
    );
    if let Some(url) = &prefs.prometheus_url {
        document.insert(
            "prometheus_url".into(),
            serde_json::Value::String(url.clone()),
        );
    }
    document.insert(
        "prometheus_auto".into(),
        serde_json::Value::Bool(prefs.prometheus_auto),
    );
    if !prefs.kubeconfig_files.is_empty() {
        document.insert(
            "kubeconfig_files".into(),
            serde_json::Value::Array(
                prefs
                    .kubeconfig_files
                    .iter()
                    .map(|file| serde_json::Value::String(file.clone()))
                    .collect(),
            ),
        );
    }
    if !prefs.kubeconfig_dirs.is_empty() {
        document.insert(
            "kubeconfig_dirs".into(),
            serde_json::Value::Array(
                prefs
                    .kubeconfig_dirs
                    .iter()
                    .map(|dir| serde_json::Value::String(dir.clone()))
                    .collect(),
            ),
        );
    }
    if !prefs.cluster_prefs.is_empty() {
        let mut clusters = serde_json::Map::new();
        for (context, entry) in &prefs.cluster_prefs {
            let mut object = serde_json::Map::new();
            for (key, value) in [
                ("color", &entry.color),
                ("default_namespace", &entry.default_namespace),
                ("debug_image", &entry.debug_image),
                ("node_shell_image", &entry.node_shell_image),
                ("kubectl_path", &entry.kubectl_path),
            ] {
                if let Some(value) = value {
                    object.insert(key.into(), serde_json::Value::String(value.clone()));
                }
            }
            if !object.is_empty() {
                clusters.insert(context.clone(), serde_json::Value::Object(object));
            }
        }
        document.insert("cluster_prefs".into(), serde_json::Value::Object(clusters));
    }
    document.insert("ai_width".into(), serde_json::json!(prefs.ai_width));
    document.insert(
        "detail_width".into(),
        serde_json::json!(prefs.detail_width),
    );
    document.insert("ui_scale".into(), serde_json::json!(prefs.ui_scale));
    document.insert(
        "rail_expanded".into(),
        serde_json::Value::Bool(prefs.rail_expanded),
    );
    document.insert(
        "debug_image".into(),
        serde_json::Value::String(prefs.debug_image.clone()),
    );
    document.insert(
        "node_shell_image".into(),
        serde_json::Value::String(prefs.node_shell_image.clone()),
    );
    document.insert(
        "update_channel".into(),
        serde_json::Value::String(prefs.update_channel.clone()),
    );
    document.insert(
        "update_check_on_startup".into(),
        serde_json::Value::Bool(prefs.update_check_on_startup),
    );
    if !prefs.cluster_aliases.is_empty() {
        let aliases: serde_json::Map<String, serde_json::Value> = prefs
            .cluster_aliases
            .iter()
            .map(|(context, alias)| (context.clone(), serde_json::Value::String(alias.clone())))
            .collect();
        document.insert(
            "cluster_aliases".into(),
            serde_json::Value::Object(aliases),
        );
    }
    if !prefs.pinned.is_empty() {
        document.insert(
            "pinned".into(),
            serde_json::Value::Array(
                prefs
                    .pinned
                    .iter()
                    .map(|panel| serde_json::Value::String(panel.clone()))
                    .collect(),
            ),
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

pub fn prometheus_auto() -> bool {
    store()
        .lock()
        .map(|prefs| prefs.prometheus_auto)
        .unwrap_or(true)
}

pub fn set_prometheus_auto(auto: bool) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.prometheus_auto = auto;
    save(&prefs);
}

pub fn kubeconfig_files() -> Vec<String> {
    store()
        .lock()
        .map(|prefs| prefs.kubeconfig_files.clone())
        .unwrap_or_default()
}

pub fn set_kubeconfig_files(files: Vec<String>) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    let mut unique: Vec<String> = Vec::new();
    for file in files {
        let file = file.trim().to_string();
        if !file.is_empty() && !unique.contains(&file) {
            unique.push(file);
        }
    }
    prefs.kubeconfig_files = unique;
    save(&prefs);
    drop(prefs);
    apply_kubeconfig_files();
}

/// Hand the named files to the kubeconfig reader. This is process discovery
/// configuration; the active cluster fiber does not depend on it, so changing
/// it never reconnects a session.
pub fn apply_kubeconfig_files() {
    let files = kubeconfig_files()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    cairn_kube::kubeconfig::set_extra_files(files);
    let dirs = kubeconfig_dirs()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    cairn_kube::kubeconfig::set_extra_dirs(dirs);
}

pub fn kubeconfig_dirs() -> Vec<String> {
    store()
        .lock()
        .map(|prefs| prefs.kubeconfig_dirs.clone())
        .unwrap_or_default()
}

pub fn set_kubeconfig_dirs(dirs: Vec<String>) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.kubeconfig_dirs = dirs;
    save(&prefs);
}

/// Per-cluster overrides keyed by kubeconfig context name (or `cairn-demo`).
/// Every field is optional: unset means "inherit the global setting".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClusterPrefs {
    pub color: Option<String>,
    pub default_namespace: Option<String>,
    pub debug_image: Option<String>,
    pub node_shell_image: Option<String>,
    pub kubectl_path: Option<String>,
}

/// The preference key for a cluster source.
pub fn source_key(source: &cairn_kube::ClusterSource) -> String {
    match source {
        cairn_kube::ClusterSource::Kubeconfig { context, .. } => context.clone(),
        cairn_kube::ClusterSource::Demo => "cairn-demo".to_string(),
        cairn_kube::ClusterSource::Url { server } => server.clone(),
        cairn_kube::ClusterSource::None => String::new(),
    }
}

fn update_cluster_prefs(context: &str, change: impl FnOnce(&mut ClusterPrefs)) {
    if context.is_empty() {
        return;
    }
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    let entry = prefs.cluster_prefs.entry(context.to_string()).or_default();
    change(entry);
    if *entry == ClusterPrefs::default() {
        prefs.cluster_prefs.remove(context);
    }
    save(&prefs);
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub fn cluster_color(context: &str) -> Option<String> {
    store()
        .lock()
        .ok()
        .and_then(|prefs| prefs.cluster_prefs.get(context).and_then(|p| p.color.clone()))
}

pub fn set_cluster_color(context: &str, color: Option<&str>) {
    let color = clean(color).filter(|token| {
        cairn_ui::theme::CLUSTER_COLOR_TOKENS.contains(&token.as_str())
    });
    update_cluster_prefs(context, |entry| entry.color = color);
}

pub fn cluster_default_namespace(context: &str) -> Option<String> {
    store()
        .lock()
        .ok()
        .and_then(|prefs| {
            prefs
                .cluster_prefs
                .get(context)
                .and_then(|p| p.default_namespace.clone())
        })
}

pub fn set_cluster_default_namespace(context: &str, namespace: Option<&str>) {
    let namespace = clean(namespace);
    update_cluster_prefs(context, |entry| entry.default_namespace = namespace);
}

pub fn cluster_debug_image(context: &str) -> String {
    store()
        .lock()
        .ok()
        .and_then(|prefs| {
            prefs
                .cluster_prefs
                .get(context)
                .and_then(|p| p.debug_image.clone())
                .or_else(|| Some(prefs.debug_image.clone()))
        })
        .unwrap_or_else(|| DEFAULT_DEBUG_IMAGE.to_string())
}

pub fn set_cluster_debug_image(context: &str, image: Option<&str>) {
    let image = clean(image);
    update_cluster_prefs(context, |entry| entry.debug_image = image);
}

pub fn cluster_node_shell_image(context: &str) -> String {
    store()
        .lock()
        .ok()
        .and_then(|prefs| {
            prefs
                .cluster_prefs
                .get(context)
                .and_then(|p| p.node_shell_image.clone())
                .or_else(|| Some(prefs.node_shell_image.clone()))
        })
        .unwrap_or_else(|| DEFAULT_NODE_SHELL_IMAGE.to_string())
}

pub fn set_cluster_node_shell_image(context: &str, image: Option<&str>) {
    let image = clean(image);
    update_cluster_prefs(context, |entry| entry.node_shell_image = image);
}

pub fn cluster_kubectl(context: &str) -> Option<String> {
    store()
        .lock()
        .ok()
        .and_then(|prefs| {
            prefs
                .cluster_prefs
                .get(context)
                .and_then(|p| p.kubectl_path.clone())
        })
}

pub fn set_cluster_kubectl(context: &str, path: Option<&str>) {
    let path = clean(path);
    update_cluster_prefs(context, |entry| entry.kubectl_path = path);
}

pub fn detail_width() -> f32 {
    store()
        .lock()
        .map(|prefs| prefs.detail_width)
        .unwrap_or(DEFAULT_DETAIL_WIDTH)
}

pub fn set_detail_width(width: f32) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.detail_width = width.clamp(0.0, MAX_DETAIL_WIDTH);
    save(&prefs);
}

pub fn ai_width() -> f32 {
    store()
        .lock()
        .map(|prefs| prefs.ai_width)
        .unwrap_or(DEFAULT_AI_WIDTH)
}

pub fn set_ai_width(width: f32) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.ai_width = width.clamp(MIN_AI_WIDTH, 720.0);
    save(&prefs);
}

/// Operator UI scale; 0 means automatic.
pub fn ui_scale() -> f32 {
    store().lock().map(|prefs| prefs.ui_scale).unwrap_or(0.0)
}

pub fn set_ui_scale(scale: f32) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.ui_scale = if scale <= 0.0 {
        0.0
    } else {
        scale.clamp(0.75, 2.0)
    };
    save(&prefs);
}

/// Short display name the operator gave to a cluster context, if any.
pub fn cluster_alias(context: &str) -> Option<String> {
    store()
        .lock()
        .ok()
        .and_then(|prefs| prefs.cluster_aliases.get(context).cloned())
}

pub fn set_cluster_alias(context: &str, alias: Option<String>) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    let alias = alias
        .map(|alias| alias.trim().to_string())
        .filter(|alias| !alias.is_empty());
    match alias {
        Some(alias) => {
            prefs.cluster_aliases.insert(context.to_string(), alias);
        }
        None => {
            prefs.cluster_aliases.remove(context);
        }
    }
    save(&prefs);
}

pub fn rail_expanded() -> bool {
    store()
        .lock()
        .map(|prefs| prefs.rail_expanded)
        .unwrap_or(true)
}

pub fn set_rail_expanded(expanded: bool) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.rail_expanded = expanded;
    save(&prefs);
}

pub fn pinned_panels() -> BTreeSet<String> {
    store()
        .lock()
        .map(|prefs| prefs.pinned.clone())
        .unwrap_or_default()
}

pub fn set_panel_pinned(key: &str, pinned: bool) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    if pinned {
        prefs.pinned.insert(key.to_string());
    } else {
        prefs.pinned.remove(key);
    }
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

pub fn column_widths(kind: &str) -> BTreeMap<String, f32> {
    store()
        .lock()
        .map(|prefs| prefs.column_widths.get(kind).cloned().unwrap_or_default())
        .unwrap_or_default()
}

pub fn set_column_width(kind: &str, title: &str, width: f32) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    let entry = prefs.column_widths.entry(kind.to_string()).or_default();
    entry.insert(title.to_string(), width.clamp(48.0, 560.0));
    save(&prefs);
}

pub fn debug_image() -> String {
    store()
        .lock()
        .map(|prefs| prefs.debug_image.clone())
        .unwrap_or_else(|_| DEFAULT_DEBUG_IMAGE.to_string())
}

pub fn set_debug_image(image: &str) {
    let image = image.trim();
    let image = if image.is_empty() {
        DEFAULT_DEBUG_IMAGE.to_string()
    } else {
        image.to_string()
    };
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.debug_image = image;
    save(&prefs);
}

pub fn node_shell_image() -> String {
    store()
        .lock()
        .map(|prefs| prefs.node_shell_image.clone())
        .unwrap_or_else(|_| DEFAULT_NODE_SHELL_IMAGE.to_string())
}

pub fn set_node_shell_image(image: &str) {
    let image = image.trim();
    let image = if image.is_empty() {
        DEFAULT_NODE_SHELL_IMAGE.to_string()
    } else {
        image.to_string()
    };
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.node_shell_image = image;
    save(&prefs);
}

pub fn update_channel() -> String {
    store()
        .lock()
        .map(|prefs| prefs.update_channel.clone())
        .unwrap_or_else(|_| "stable".to_string())
}

pub fn set_update_channel(channel: &str) {
    let channel = if channel.eq_ignore_ascii_case("beta") {
        "beta"
    } else {
        "stable"
    };
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.update_channel = channel.to_string();
    save(&prefs);
}

pub fn update_check_on_startup() -> bool {
    store()
        .lock()
        .map(|prefs| prefs.update_check_on_startup)
        .unwrap_or(true)
}

pub fn set_update_check_on_startup(enabled: bool) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.update_check_on_startup = enabled;
    save(&prefs);
}

pub fn reset_columns(kind: &str) {
    let Ok(mut prefs) = store().lock() else {
        return;
    };
    prefs.hidden.remove(kind);
    prefs.column_widths.remove(kind);
    save(&prefs);
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    #[test]
    fn preferences_round_trip() {
        let prefs = decode(
            r#"{"columns":{"Deployment":["Labels","Images"]},"prometheus_url":"http://localhost:9090","prometheus_auto":false,"kubeconfig_files":["C:////kube////team.yaml"],"pinned":["acme.hello/board"],"detail_width":580,"ai_width":520,"column_widths":{"Pod":{"Name":280,"CPU":90}}}"#,
        );
        assert_eq!(
            prefs.prometheus_url.as_deref(),
            Some("http://localhost:9090")
        );
        assert!(!prefs.prometheus_auto);
        assert_eq!(prefs.kubeconfig_files.len(), 1);
        assert!(prefs.pinned.contains("acme.hello/board"));
        assert_eq!(prefs.detail_width, 580.0);
        assert_eq!(prefs.ai_width, 520.0);
        assert_eq!(prefs.column_widths["Pod"]["Name"], 280.0);
        assert_eq!(prefs.column_widths["Pod"]["CPU"], 90.0);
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
        assert_eq!(again.kubeconfig_files, prefs.kubeconfig_files);
        assert_eq!(again.pinned, prefs.pinned);
        assert!(!again.prometheus_auto);
        assert_eq!(again.detail_width, 580.0);
        assert_eq!(again.ai_width, 520.0);
        assert_eq!(again.column_widths["Pod"]["Name"], 280.0);
    }

    #[test]
    fn cluster_preferences_round_trip_and_reject_unknown_colours() {
        let prefs = decode(
            r#"{"kubeconfig_dirs":["C:/kube/configs"],"cluster_prefs":{"prod":{"color":"purple","default_namespace":"payments","debug_image":"busybox:1.37","node_shell_image":"nicolaka/netshoot:v1","kubectl_path":"C:/bin/kubectl.exe"},"empty":{}}}"#,
        );
        assert_eq!(prefs.kubeconfig_dirs, vec!["C:/kube/configs".to_string()]);
        let prod = prefs.cluster_prefs.get("prod").expect("prod prefs");
        assert_eq!(prod.color.as_deref(), Some("purple"));
        assert_eq!(prod.default_namespace.as_deref(), Some("payments"));
        assert_eq!(prod.kubectl_path.as_deref(), Some("C:/bin/kubectl.exe"));
        assert!(!prefs.cluster_prefs.contains_key("empty"));
        let again = decode(&encode(&prefs));
        assert_eq!(again.kubeconfig_dirs, prefs.kubeconfig_dirs);
        assert_eq!(again.cluster_prefs.get("prod"), Some(prod));
        let unknown = decode(r#"{"cluster_prefs":{"prod":{"color":"chartreuse"}}}"#);
        assert_eq!(unknown.cluster_prefs.get("prod").and_then(|p| p.color.as_deref()), None);
    }

    #[test]
    fn update_preferences_default_and_round_trip() {
        let defaults = decode("{}");
        assert_eq!(defaults.update_channel, "stable");
        assert!(defaults.update_check_on_startup);
        let prefs = decode(r#"{"update_channel":"Beta","update_check_on_startup":false}"#);
        assert_eq!(prefs.update_channel, "beta");
        assert!(!prefs.update_check_on_startup);
        let again = decode(&encode(&prefs));
        assert_eq!(again.update_channel, "beta");
        assert!(!again.update_check_on_startup);
        let weird = decode(r#"{"update_channel":"nightly-xyz"}"#);
        assert_eq!(weird.update_channel, "stable");
    }

    #[test]
    fn debug_image_defaults_and_round_trips() {
        let prefs = decode("{}");
        assert_eq!(prefs.debug_image, super::DEFAULT_DEBUG_IMAGE);
        let prefs = decode(r#"{"debug_image":"nicolaka/netshoot:latest","node_shell_image":"busybox:1"}"#);
        assert_eq!(prefs.debug_image, "nicolaka/netshoot:latest");
        assert_eq!(prefs.node_shell_image, "busybox:1");
        let again = decode(&encode(&prefs));
        assert_eq!(again.debug_image, "nicolaka/netshoot:latest");
        assert_eq!(again.node_shell_image, "busybox:1");
    }

    #[test]
    fn a_broken_or_foreign_file_degrades_to_defaults() {
        assert!(decode("not json").hidden.is_empty());
        assert!(decode(r#"{"windows":{"x":1}}"#).hidden.is_empty());
        assert!(decode(r#"{"columns":{"Pod":"nope"}}"#).hidden.is_empty());
    }
}
