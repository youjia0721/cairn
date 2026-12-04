//! Discovery and reconciliation (specification §6).
//!
//! Manifests are the configuration tree. `entries()` turns them into
//! `cairn_core::loader::Entry` values, so the existing loader does all the
//! work: create, rebuild, disable, remove — children first, no restart.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use cairn_core::loader::Entry;
use cairn_core::{Component, ConfigValue};

use crate::bridge::bridge_component;
use crate::host::ExtensionRef;
use crate::manifest::{ExtensionManifest, ModuleKind};
use crate::native::NativeExtension;
use crate::trust::TrustPolicy;
use crate::sample;
use crate::wasm::WasmExtension;

pub struct ExtensionSpec {
    pub manifest: ExtensionManifest,
    /// Cached so repeated reconciliation keeps the same component identity.
    pub component: Component,
    pub enabled: bool,
    /// How the loader authenticated the code, as a short label for the panel.
    /// `None` for host-compiled components, which have no file to sign.
    pub trust: Option<String>,
}

impl ExtensionSpec {
    pub fn new(manifest: ExtensionManifest, ext: ExtensionRef) -> ExtensionSpec {
        let trust = ext.trust().map(|verdict| verdict.label());
        let component = bridge_component(ext, &manifest);
        ExtensionSpec {
            enabled: !manifest.disabled,
            manifest,
            component,
            trust,
        }
    }

    /// Used by first-party components that follow the manifest but are compiled
    /// into the host (the AI assistant is one). The component is still an
    /// ordinary `cairn_core::Component`; only the factory lookup is bypassed.
    pub fn from_parts(
        manifest: ExtensionManifest,
        component: Component,
        enabled: bool,
    ) -> ExtensionSpec {
        ExtensionSpec {
            enabled: enabled && !manifest.disabled,
            manifest,
            component,
            trust: None,
        }
    }

    pub fn id(&self) -> String {
        format!("ext/{}", self.manifest.name)
    }

    pub fn entry(&self) -> Entry {
        Entry::new(
            self.id(),
            self.component.clone(),
            ConfigValue::new(self.manifest.version.clone()),
        )
        .disabled(!self.enabled)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScanReport {
    pub directory: Option<PathBuf>,
    pub loaded: Vec<String>,
    pub errors: Vec<String>,
}

/// One panel contributed by an installed extension.
#[derive(Clone, Debug)]
pub struct PanelEntry {
    pub extension: String,
    pub panel: crate::manifest::PanelSpec,
    pub enabled: bool,
}

pub struct ExtensionSet {
    pub specs: Vec<ExtensionSpec>,
    pub report: ScanReport,
}

impl ExtensionSet {
    pub fn empty() -> ExtensionSet {
        ExtensionSet {
            specs: Vec::new(),
            report: ScanReport::default(),
        }
    }

    /// Read every manifest under `dir` — either a flat `*.json` file (P1
    /// layout) or a component directory `name/manifest.json` (P2 layout) —
    /// validate it and pair it with an implementation. Bad manifests are
    /// reported, never fatal.
    pub fn from_dir(dir: &Path, factories: &HashMap<String, ExtensionRef>) -> ExtensionSet {
        ExtensionSet::from_dir_filtered(dir, factories, &HashSet::new())
    }

    /// Same as [`ExtensionSet::from_dir`], but manifests whose name is already
    /// provided by a host-compiled builtin are only *recorded*, not paired with
    /// a factory. This is how the AI assistant ships a real manifest without
    /// pretending its code is dynamically loaded (P1).
    pub fn from_dir_filtered(
        dir: &Path,
        factories: &HashMap<String, ExtensionRef>,
        builtins: &HashSet<String>,
    ) -> ExtensionSet {
        let mut report = ScanReport {
            directory: Some(dir.to_path_buf()),
            ..ScanReport::default()
        };
        // The policy belongs to the directory, like the manifests it governs.
        // A malformed trust.json is reported and the strict policy is used, so
        // a typo can only make loading more restrictive, never less.
        let policy = match TrustPolicy::load(dir) {
            Ok(policy) => policy,
            Err(error) => {
                report.errors.push(error);
                TrustPolicy::strict()
            }
        };
        let mut specs = Vec::new();
        let paths = match manifest_paths(dir) {
            Ok(paths) => paths,
            Err(error) => {
                report.errors.push(error);
                return ExtensionSet { specs, report };
            }
        };
        for path in paths {
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    report.errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            let manifest = match ExtensionManifest::parse(&text) {
                Ok(manifest) => manifest,
                Err(error) => {
                    report.errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            if builtins.contains(&manifest.name) {
                report.loaded.push(manifest.name.clone());
                continue;
            }
            let implementation = match manifest.module_kind() {
                ModuleKind::InProcess => {
                    let id = manifest.entry_id().to_string();
                    match factories.get(&id) {
                        Some(factory) => Ok(factory.clone()),
                        None => Err(format!(
                            "{}: no component registered for entry `{id}`",
                            path.display()
                        )),
                    }
                }
                kind => {
                    // Dynamic modules resolve relative to the manifest itself,
                    // never relative to the working directory.
                    let base = path.parent().unwrap_or(dir);
                    let opened = match kind {
                        ModuleKind::Native => {
                            NativeExtension::open(manifest.clone(), base, &policy)
                        }
                        ModuleKind::Wasm => WasmExtension::open(manifest.clone(), base, &policy),
                        ModuleKind::InProcess => unreachable!(),
                    };
                    opened.map_err(|error| format!("{}: {error}", path.display()))
                }
            };
            match implementation {
                Ok(component) => {
                    report.loaded.push(manifest.name.clone());
                    specs.push(ExtensionSpec::new(manifest, component));
                }
                Err(error) => report.errors.push(error),
            }
        }
        ExtensionSet { specs, report }
    }

    /// Look next to the executable, then in the working directory. If neither
    /// has manifests, fall back to the bundled example components so a fresh
    /// checkout still demonstrates the mechanism.
    pub fn load_default(factories: &HashMap<String, ExtensionRef>) -> ExtensionSet {
        ExtensionSet::load_default_with(factories, Vec::new())
    }

    /// [`ExtensionSet::load_default`] plus host-compiled builtins. A manifest on
    /// disk with the same name as a builtin is still validated and counted, but
    /// the builtin's component wins: the manifest cannot replace host code in P1.
    pub fn load_default_with(
        factories: &HashMap<String, ExtensionRef>,
        builtins: Vec<ExtensionSpec>,
    ) -> ExtensionSet {
        let builtin_names: HashSet<String> = builtins
            .iter()
            .map(|spec| spec.manifest.name.clone())
            .collect();
        let mut dirs = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                dirs.push(parent.join("extensions"));
                // macOS bundle: Contents/MacOS/Cairn → Contents/Resources.
                if let Some(contents) = parent.parent() {
                    dirs.push(contents.join("Resources").join("extensions"));
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            dirs.push(cwd.join("extensions"));
        }
        let mut set = None;
        for dir in &dirs {
            if dir.is_dir() && has_manifest(dir) {
                set = Some(ExtensionSet::from_dir_filtered(
                    dir, factories, &builtin_names,
                ));
                break;
            }
        }
        let mut set = match set {
            Some(set) => set,
            None => {
                let mut set = ExtensionSet::empty();
                set.report.directory = None;
                for json in sample::builtin_manifests() {
                    match ExtensionManifest::parse(json) {
                        Ok(manifest) => {
                            if builtin_names.contains(&manifest.name) {
                                continue;
                            }
                            let id = manifest.entry_id().to_string();
                            if let Some(factory) = factories.get(&id) {
                                set.report.loaded.push(manifest.name.clone());
                                set.specs.push(ExtensionSpec::new(manifest, factory.clone()));
                            } else {
                                set.report
                                    .errors
                                    .push(format!("bundled manifest has no factory `{id}`"));
                            }
                        }
                        Err(error) => set.report.errors.push(error),
                    }
                }
                set
            }
        };
        for spec in builtins {
            if set
                .specs
                .iter()
                .any(|existing| existing.manifest.name == spec.manifest.name)
            {
                continue;
            }
            if !set.report.loaded.contains(&spec.manifest.name) {
                set.report.loaded.push(spec.manifest.name.clone());
            }
            set.specs.push(spec);
        }
        set
    }

    /// Every panel declared by an installed extension, in manifest order.
    pub fn panels(&self) -> Vec<PanelEntry> {
        self.specs
            .iter()
            .flat_map(|spec| {
                spec.manifest.panels.iter().map(|panel| PanelEntry {
                    extension: spec.manifest.name.clone(),
                    panel: panel.clone(),
                    enabled: spec.enabled,
                })
            })
            .collect()
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.specs.iter().map(ExtensionSpec::entry).collect()
    }

    pub fn len(&self) -> usize {
        self.specs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        if let Some(spec) = self.specs.iter_mut().find(|s| s.manifest.name == name) {
            spec.enabled = enabled;
            true
        } else {
            false
        }
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        self.specs
            .iter()
            .find(|s| s.manifest.name == name)
            .is_some_and(|s| s.enabled)
    }

    pub fn names(&self) -> Vec<String> {
        self.specs
            .iter()
            .map(|s| s.manifest.name.clone())
            .collect()
    }
}

fn has_manifest(dir: &Path) -> bool {
    manifest_paths(dir)
        .is_ok_and(|paths| !paths.is_empty())
}

/// Every manifest in `dir`, sorted for deterministic reconciliation: flat
/// `*.json` files plus one level of `name/manifest.json` directories.
/// `trust.json` is excluded — it is the policy that governs these manifests.
fn manifest_paths(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("{}: cannot read directory: {error}", dir.display()))?;
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // `trust.json` sits in the same directory and is a policy, not a
        // component. Reading it as a manifest would report a broken extension
        // on every scan of a directory that has a policy.
        if path.file_name().is_some_and(|name| name == "trust.json") {
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        } else if path.is_dir() {
            let nested = path.join("manifest.json");
            if nested.is_file() {
                paths.push(nested);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

/// Convenience for the application: the bundled example factories.
pub fn default_factories() -> (HashMap<String, ExtensionRef>, sample::SampleCounters) {
    sample::sample_factories()
}
