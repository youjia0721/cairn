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
use crate::manifest::ExtensionManifest;
use crate::sample;

pub struct ExtensionSpec {
    pub manifest: ExtensionManifest,
    /// Cached so repeated reconciliation keeps the same component identity.
    pub component: Component,
    pub enabled: bool,
}

impl ExtensionSpec {
    pub fn new(manifest: ExtensionManifest, ext: ExtensionRef) -> ExtensionSpec {
        let component = bridge_component(ext, &manifest);
        ExtensionSpec::from_parts(manifest, component, true)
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

    /// Read every `*.json` manifest in `dir`, validate it and pair it with the
    /// factory named by `entry`. Bad manifests are reported, never fatal.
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
        let mut specs = Vec::new();
        let mut paths: Vec<PathBuf> = match fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
                .collect(),
            Err(error) => {
                report
                    .errors
                    .push(format!("{}: cannot read directory: {error}", dir.display()));
                Vec::new()
            }
        };
        paths.sort();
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
            let id = manifest.entry_id().to_string();
            let Some(factory) = factories.get(&id) else {
                report.errors.push(format!(
                    "{}: no component registered for entry `{id}`",
                    path.display()
                ));
                continue;
            };
            report.loaded.push(manifest.name.clone());
            specs.push(ExtensionSpec::new(manifest, factory.clone()));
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
    fs::read_dir(dir)
        .ok()
        .is_some_and(|mut entries| {
            entries.any(|e| {
                e.ok()
                    .is_some_and(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            })
        })
}

/// Convenience for the application: the bundled example factories.
pub fn default_factories() -> (HashMap<String, ExtensionRef>, sample::SampleCounters) {
    sample::sample_factories()
}
