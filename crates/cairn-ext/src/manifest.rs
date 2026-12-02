//! The manifest (specification §1).
//!
//! A manifest is the only thing a third party has to publish. It is declarative
//! and serializable, so `Loader::render` can reconcile it exactly like the two
//! built-in entries — the loader never learns that extensions exist.

use serde::{Deserialize, Serialize};

use crate::keys::validate_key;

/// A declared coeffect: the key and the schema the component expects/provides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeySpec {
    pub key: String,
    pub schema: String,
}

/// A panel the component contributes to the workbench.
///
/// P1 renders panels with a host-compiled renderer registered under `renderer`
/// (for example `cairn.chat`). The panel is still declared by the component and
/// reconciled through the same manifest, so the host does not special-case a
/// vendor: any extension that declares the same renderer gets the same surface.
/// P2 replaces this with a declarative view protocol; the manifest shape is
/// designed to survive that change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelSpec {
    /// Stable identifier within the extension, e.g. `assistant`.
    pub id: String,
    /// Title shown in the navigator and the tab strip.
    pub title: String,
    /// Lucide icon name, e.g. `bot`. Optional.
    #[serde(default)]
    pub icon: String,
    /// Host renderer id. Defaults to `id` when omitted.
    #[serde(default)]
    pub renderer: String,
    /// Key whose value is a [`crate::view::VIEW_SCHEMA`] tree. When set, the
    /// host renders the panel with its declarative interpreter and `renderer`
    /// must stay empty — a panel has exactly one surface.
    #[serde(default)]
    pub view: String,
}

impl PanelSpec {
    pub fn renderer_id(&self) -> &str {
        if !self.view.is_empty() {
            crate::view::VIEW_RENDERER
        } else if self.renderer.is_empty() {
            &self.id
        } else {
            &self.renderer
        }
    }

    /// True when this panel is described as data rather than host code.
    pub fn is_declarative(&self) -> bool {
        !self.view.is_empty()
    }
}

/// Where the implementation of a component lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleKind {
    /// Compiled into the host and found by `entry` in the factory registry.
    InProcess,
    /// A native shared library exporting [`crate::abi::ENTRY_SYMBOL`].
    Native,
    /// A WebAssembly module exporting the same symbol.
    Wasm,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtensionManifest {
    /// Namespaced identity, e.g. `acme.hello`.
    pub name: String,
    /// Semantic version of the component.
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Keys this component installs bindings for.
    #[serde(default)]
    pub provides: Vec<KeySpec>,
    /// Keys this component needs. `inject` in the core, capability request in §6.3.
    #[serde(default)]
    pub injects: Vec<KeySpec>,
    /// Panels this component contributes to the workbench.
    #[serde(default)]
    pub panels: Vec<PanelSpec>,
    /// Extra capabilities the orchestrator may review before load.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Effects crossing the system boundary (paper §6.1). Must be declared.
    #[serde(default)]
    pub external_effects: Vec<String>,
    /// Factory/symbol id used by the registry to find the implementation.
    #[serde(default)]
    pub entry: String,
    /// Path to a dynamic module, relative to the manifest's directory.
    ///
    /// Empty means the implementation is linked into the host and found by
    /// `entry`. A non-empty value makes the loader open the file instead, and
    /// `entry` must then stay empty: a manifest names exactly one source of
    /// implementation, never two. Absolute paths and `..` are rejected, so a
    /// component can only ship code inside its own directory.
    #[serde(default)]
    pub module: String,
    /// Administratively off. Reconciles through `Entry::disabled`.
    #[serde(default)]
    pub disabled: bool,
}

/// Strip a leading UTF-8 byte-order mark.
///
/// Both manifests and `trust.json` are meant to be hand-edited, and the two
/// editors a Windows user is most likely to reach for — Notepad and
/// PowerShell's `Out-File` — prepend a BOM by default. `serde_json` rejects it
/// as a syntax error, which would make a perfectly correct policy file look
/// malformed and push the directory into the strict fallback. Tolerating the
/// prefix costs nothing and removes a failure mode that has nothing to do with
/// the content of the file.
pub(crate) fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

impl ExtensionManifest {
    pub fn parse(json: &str) -> Result<ExtensionManifest, String> {
        let manifest: ExtensionManifest = serde_json::from_str(strip_bom(json))
            .map_err(|e| format!("invalid manifest JSON: {e}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn entry_id(&self) -> &str {
        if self.entry.is_empty() {
            &self.name
        } else {
            &self.entry
        }
    }

    /// Which loader owns this component. Derived from `module`, so the two can
    /// never disagree.
    pub fn module_kind(&self) -> ModuleKind {
        if self.module.is_empty() {
            return ModuleKind::InProcess;
        }
        if self
            .module
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wasm"))
        {
            ModuleKind::Wasm
        } else {
            ModuleKind::Native
        }
    }

    /// A module path is a *relative* path inside the component's own directory.
    /// Rejecting absolute paths, drive letters and `..` at load time is the
    /// cheapest possible containment: whatever the component does at runtime,
    /// the host never opens a file the manifest did not ship.
    fn validate_module(&self) -> Result<(), String> {
        if self.module.is_empty() {
            return Ok(());
        }
        if !self.entry.is_empty() {
            return Err(format!(
                "{}: set either `module` or `entry`, not both — one manifest, one implementation",
                self.name
            ));
        }
        if self.module.contains(':')
            || self.module.starts_with('/')
            || self.module.starts_with('\\')
            || std::path::Path::new(&self.module).is_absolute()
        {
            return Err(format!(
                "{}: module `{}` must be a relative path inside the component directory",
                self.name, self.module
            ));
        }
        for part in self.module.split(['/', '\\']) {
            if part.is_empty() || part == "." || part == ".." {
                return Err(format!(
                    "{}: module `{}` contains an empty, `.` or `..` segment",
                    self.name, self.module
                ));
            }
        }
        let extension = std::path::Path::new(&self.module)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase());
        match extension.as_deref() {
            Some("dll") | Some("wasm") => Ok(()),
            _ => Err(format!(
                "{}: module `{}` must end in .dll or .wasm",
                self.name, self.module
            )),
        }
    }

    /// Validate naming, versioning, schema declarations and self-dependency.
    /// This is the load-time review of the paper's §6.3: everything a component
    /// may reach is known *before* it runs.
    pub fn validate(&self) -> Result<(), String> {
        if !is_package_name(&self.name) {
            return Err(format!(
                "extension name `{}` must be a dotted lowercase identifier, e.g. acme.hello",
                self.name
            ));
        }
        let parts: Vec<&str> = self.version.split('.').collect();
        if parts.len() != 3 || parts.iter().any(|p| p.parse::<u32>().is_err()) {
            return Err(format!(
                "version `{}` must be major.minor.patch",
                self.version
            ));
        }
        for (label, specs) in [("provides", &self.provides), ("injects", &self.injects)] {
            for spec in specs {
                validate_key(&spec.key)?;
                if spec.schema.is_empty() {
                    return Err(format!("{label} key `{}` has no schema", spec.key));
                }
                if !spec
                    .schema
                    .ends_with(&format!(".v{}", crate::keys::key_major(&spec.key).unwrap_or(0)))
                {
                    return Err(format!(
                        "{label} key `{}`: schema `{}` must end in .v<major>",
                        spec.key, spec.schema
                    ));
                }
            }
        }
        let mut panel_ids = std::collections::HashSet::new();
        for panel in &self.panels {
            if !is_simple_ident(&panel.id) {
                return Err(format!(
                    "panel id `{}` must be a lowercase identifier, e.g. assistant",
                    panel.id
                ));
            }
            if panel.title.trim().is_empty() {
                return Err(format!("panel `{}` has no title", panel.id));
            }
            if !panel_ids.insert(panel.id.as_str()) {
                return Err(format!("duplicate panel id `{}`", panel.id));
            }
            if !panel.icon.is_empty() && !is_simple_ident(&panel.icon) {
                return Err(format!(
                    "panel `{}`: icon `{}` must be a lowercase identifier",
                    panel.id, panel.icon
                ));
            }
            if !panel.renderer.is_empty() && !is_renderer_id(&panel.renderer) {
                return Err(format!(
                    "panel `{}`: renderer `{}` must be a dotted lowercase identifier",
                    panel.id, panel.renderer
                ));
            }
            if !panel.view.is_empty() {
                if !panel.renderer.is_empty() {
                    return Err(format!(
                        "panel `{}`: set either `view` or `renderer`, not both — \
                         one panel, one surface",
                        panel.id
                    ));
                }
                if panel.view == crate::view::VIEW_RENDERER {
                    return Err(format!(
                        "panel `{}`: `view` takes a key, not the reserved renderer id",
                        panel.id
                    ));
                }
                validate_key(&panel.view)
                    .map_err(|error| format!("panel `{}`: {error}", panel.id))?;
            }
        }
        let mut seen = std::collections::HashSet::new();
        for spec in &self.provides {
            if !seen.insert(spec.key.as_str()) {
                return Err(format!("duplicate provided key `{}`", spec.key));
            }
        }
        for spec in &self.injects {
            if seen.contains(spec.key.as_str()) {
                return Err(format!(
                    "extension `{}` would depend on its own key `{}` (a §6.5 cycle)",
                    self.name, spec.key
                ));
            }
        }
        for effect in &self.external_effects {
            if effect.trim().is_empty() {
                return Err("external_effects must not contain empty entries".into());
            }
        }
        self.validate_module()?;
        Ok(())
    }

    pub fn provided_spec(&self, key: &str) -> Option<&KeySpec> {
        self.provides.iter().find(|s| s.key == key)
    }
}

fn is_package_name(s: &str) -> bool {
    let segments: Vec<&str> = s.split('.').collect();
    segments.len() >= 2 && segments.iter().all(|part| is_simple_ident(part))
}

fn is_simple_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_lowercase() => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn is_renderer_id(s: &str) -> bool {
    !s.is_empty() && s.split('.').all(is_simple_ident)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{
        "name": "acme.hello",
        "version": "1.0.0",
        "provides": [{"key": "acme.hello/greeting@1", "schema": "acme.hello/greeting.v1"}],
        "injects": [{"key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1"}]
    }"#;

    #[test]
    fn parses_and_validates() {
        let m = ExtensionManifest::parse(VALID).unwrap();
        assert_eq!(m.entry_id(), "acme.hello");
        assert_eq!(m.provides.len(), 1);
    }

    #[test]
    fn a_byte_order_mark_does_not_invalidate_a_manifest() {
        // Both Notepad and PowerShell's `Out-File` write one by default, and a
        // manifest is meant to be hand-edited.
        let with_bom = format!("\u{feff}{VALID}");
        let m = ExtensionManifest::parse(&with_bom).expect("BOM is a prefix, not syntax");
        assert_eq!(m.name, "acme.hello");
    }

    #[test]
    fn rejects_schema_major_mismatch() {
        let bad = VALID.replace("greeting.v1", "greeting.v2");
        assert!(ExtensionManifest::parse(&bad).is_err());
    }

    #[test]
    fn rejects_self_dependency() {
        let bad = VALID.replace(
            "\"injects\": [{\"key\": \"cairn.host/cluster-snapshot@1\", \"schema\": \"cairn.host/cluster-snapshot.v1\"}]",
            "\"injects\": [{\"key\": \"acme.hello/greeting@1\", \"schema\": \"acme.hello/greeting.v1\"}]",
        );
        assert!(ExtensionManifest::parse(&bad).is_err());
    }

    #[test]
    fn rejects_unnamespaced_name() {
        let bad = VALID.replace("\"acme.hello\"", "\"hello\"");
        assert!(ExtensionManifest::parse(&bad).is_err());
    }

    #[test]
    fn accepts_and_validates_panels() {        let with_panel = VALID.replace(
            "\"injects\"",
            "\"panels\": [{\"id\": \"assistant\", \"title\": \"AI Assistant\", \"icon\": \"bot\", \"renderer\": \"cairn.chat\"}],\n        \"injects\"",
        );
        let manifest = ExtensionManifest::parse(&with_panel).unwrap();
        assert_eq!(manifest.panels.len(), 1);
        assert_eq!(manifest.panels[0].renderer_id(), "cairn.chat");

        let duplicate = with_panel.replace(
            "\"renderer\": \"cairn.chat\"",
            "\"renderer\": \"cairn.chat\"}, {\"id\": \"assistant\", \"title\": \"again\"",
        );
        assert!(ExtensionManifest::parse(&duplicate).is_err());

        let bad_renderer = with_panel.replace("cairn.chat", "Cairn Chat");
        assert!(ExtensionManifest::parse(&bad_renderer).is_err());
    }

    const DYNAMIC: &str = r#"{
        "name": "acme.native",
        "version": "1.0.0",
        "module": "module.dll",
        "provides": [{"key": "acme.native/greeting@1", "schema": "acme.native/greeting.v1"}]
    }"#;

    #[test]
    fn a_module_manifest_picks_its_loader() {
        let manifest = ExtensionManifest::parse(DYNAMIC).unwrap();
        assert_eq!(manifest.module_kind(), ModuleKind::Native);
        assert_eq!(manifest.entry_id(), "acme.native");

        let wasm = DYNAMIC.replace("module.dll", "bin/module.wasm");
        let manifest = ExtensionManifest::parse(&wasm).unwrap();
        assert_eq!(manifest.module_kind(), ModuleKind::Wasm);

        let in_process = ExtensionManifest::parse(VALID).unwrap();
        assert_eq!(in_process.module_kind(), ModuleKind::InProcess);
    }

    #[test]
    fn a_module_path_may_not_escape_its_directory() {
        for bad in [
            "C:\\windows\\system32\\evil.dll",
            "/etc/libevil.dll",
            "..\\evil.dll",
            "bin/../../evil.dll",
            "module.exe",
            "",
        ] {
            if bad.is_empty() {
                // Empty is the in-process case, not an error.
                assert!(ExtensionManifest::parse(&DYNAMIC.replace("module.dll", "")).is_ok());
                continue;
            }
            let json = DYNAMIC.replace("module.dll", &bad.replace('\\', "\\\\"));
            assert!(
                ExtensionManifest::parse(&json).is_err(),
                "module path `{bad}` must be rejected"
            );
        }
    }

    #[test]
    fn a_panel_is_either_declarative_or_a_host_renderer() {
        let with_view = VALID.replace(
            "\"injects\"",
            "\"panels\": [{\"id\": \"board\", \"title\": \"Board\", \"view\": \"acme.hello/board@1\"}],\n        \"injects\"",
        );
        let manifest = ExtensionManifest::parse(&with_view).unwrap();
        assert!(manifest.panels[0].is_declarative());
        assert_eq!(manifest.panels[0].renderer_id(), crate::view::VIEW_RENDERER);

        let both = with_view.replace(
            "\"view\": \"acme.hello/board@1\"",
            "\"view\": \"acme.hello/board@1\", \"renderer\": \"cairn.chat\"",
        );
        assert!(
            ExtensionManifest::parse(&both).is_err(),
            "one panel, one surface"
        );

        let reserved = with_view.replace("acme.hello/board@1", "cairn.view");
        assert!(
            ExtensionManifest::parse(&reserved).is_err(),
            "the reserved renderer id is not a key"
        );
    }

    #[test]
    fn module_and_entry_are_mutually_exclusive() {
        let both = DYNAMIC.replace("\"module\": \"module.dll\",", "\"module\": \"module.dll\", \"entry\": \"acme.native\",");
        assert!(ExtensionManifest::parse(&both).is_err());
    }
}
