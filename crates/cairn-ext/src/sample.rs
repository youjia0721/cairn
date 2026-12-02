//! Two example components written against the public contract.
//!
//! They live in their own module to make the point that they are *clients* of
//! `cairn-ext`, not part of the host: they only see `HostApi`, declare their
//! coeffects in a JSON manifest, and never touch `Context`. A real third party
//! would ship exactly these two things in its own crate (P1, in-process) or a
//! `cdylib` exporting `cairn_extension_v1` (P2).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde_json::json;

use crate::host::{ExtError, Extension, ExtensionHandle, ExtensionRef, HostApi, LoadOutcome, Provided};
use crate::keys::HOST_SNAPSHOT_KEY;
use crate::manifest::ExtensionManifest;
use crate::value::ExtValue;

pub const PROVIDER_MANIFEST: &str = r#"{
  "name": "acme.hello",
  "version": "1.0.0",
  "description": "Publishes a greeting built from the host's cluster snapshot.",
  "provides": [
    {"key": "acme.hello/greeting@1", "schema": "acme.hello/greeting.v1"},
    {"key": "acme.hello/board@1", "schema": "cairn.view/panel.v1"}
  ],
  "panels": [
    {"id": "board", "title": "Component status", "icon": "blocks", "view": "acme.hello/board@1"}
  ],
  "injects": [
    {"key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1"}
  ],
  "capabilities": ["cluster.read"],
  "entry": "acme.hello.provider"
}"#;

pub const CONSUMER_MANIFEST: &str = r#"{
  "name": "acme.report",
  "version": "0.2.0",
  "description": "Consumes another vendor's component and publishes a report.",
  "provides": [
    {"key": "acme.report/summary@1", "schema": "acme.report/summary.v1"}
  ],
  "injects": [
    {"key": "acme.hello/greeting@1", "schema": "acme.hello/greeting.v1"}
  ],
  "entry": "acme.report.consumer"
}"#;

pub fn builtin_manifests() -> Vec<&'static str> {
    vec![PROVIDER_MANIFEST, CONSUMER_MANIFEST]
}

#[derive(Clone, Default)]
pub struct SampleCounters {
    pub provider_loads: Arc<AtomicUsize>,
    pub provider_unloads: Arc<AtomicUsize>,
    pub consumer_loads: Arc<AtomicUsize>,
    pub consumer_unloads: Arc<AtomicUsize>,
}

impl SampleCounters {
    pub fn get(&self) -> (usize, usize, usize, usize) {
        (
            self.provider_loads.load(Ordering::SeqCst),
            self.provider_unloads.load(Ordering::SeqCst),
            self.consumer_loads.load(Ordering::SeqCst),
            self.consumer_unloads.load(Ordering::SeqCst),
        )
    }
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

fn next_handle() -> ExtensionHandle {
    NEXT_HANDLE.fetch_add(1, Ordering::SeqCst)
}

pub struct SampleProvider {
    manifest: ExtensionManifest,
    counters: SampleCounters,
}

impl Extension for SampleProvider {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn on_load(&self, host: &HostApi) -> Result<LoadOutcome, ExtError> {
        let objects = match host.get(HOST_SNAPSHOT_KEY) {
            Ok(value) => value
                .payload
                .get("objects")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            Err(error) => return Err(ExtError::Dependency(error.to_string())),
        };
        host.log(1, "hello: composed with the host snapshot");
        self.counters.provider_loads.fetch_add(1, Ordering::SeqCst);
        // The panel is data, not code: this component has no idea what a
        // widget is, and the host needs no code from it to draw one.
        let board = json!({
            "type": "column",
            "gap": "md",
            "children": [
                {"type": "heading", "text": "What this component publishes"},
                {
                    "type": "text",
                    "text": "Rendered from acme.hello/board@1. This panel is a JSON tree — the host has no code for it.",
                    "tone": "muted"
                },
                {"type": "divider"},
                {
                    "type": "key_value",
                    "title": "Snapshot",
                    "rows": [
                        {"label": "Objects", "value": objects.to_string()},
                        {"label": "Schema", "value": "cairn.view/panel.v1", "tone": "faint"}
                    ]
                },
                {
                    "type": "group",
                    "title": "What this proves",
                    "tone": "accent",
                    "children": [
                        {
                            "type": "row",
                            "gap": "sm",
                            "children": [
                                {"type": "badge", "text": "declarative", "tone": "success"},
                                {"type": "badge", "text": "no host code", "tone": "info"}
                            ]
                        },
                        {
                            "type": "list",
                            "items": [
                                "a panel is a key with a schema, like any other value",
                                "tokens, not pixels: the host owns typography and colour",
                                "no event handlers — the view is a function of what is bound"
                            ]
                        }
                    ]
                }
            ]
        });
        // Reject our own tree at load time rather than letting the panel render
        // an error the author will only see later.
        crate::view::parse(&board).map_err(ExtError::Failed)?;

        Ok(LoadOutcome {
            handle: next_handle(),
            provided: vec![
                Provided {
                    key: "acme.hello/greeting@1".into(),
                    value: ExtValue::new(
                        "acme.hello/greeting.v1",
                        json!({ "message": "hello from a third-party component", "objects": objects }),
                    ),
                },
                Provided {
                    key: "acme.hello/board@1".into(),
                    value: ExtValue::new(crate::view::VIEW_SCHEMA, board),
                },
            ],
        })
    }

    fn on_unload(&self, _handle: ExtensionHandle) {
        self.counters
            .provider_unloads
            .fetch_add(1, Ordering::SeqCst);
    }
}

pub struct SampleConsumer {
    manifest: ExtensionManifest,
    counters: SampleCounters,
}

impl Extension for SampleConsumer {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn on_load(&self, host: &HostApi) -> Result<LoadOutcome, ExtError> {
        let greeting = host
            .get("acme.hello/greeting@1")
            .map_err(|e| ExtError::Dependency(e.to_string()))?;
        let message = greeting
            .payload
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        self.counters.consumer_loads.fetch_add(1, Ordering::SeqCst);
        Ok(LoadOutcome {
            handle: next_handle(),
            provided: vec![Provided {
                key: "acme.report/summary@1".into(),
                value: ExtValue::new(
                    "acme.report/summary.v1",
                    json!({ "summary": message, "consumer": self.manifest.name }),
                ),
            }],
        })
    }

    fn on_unload(&self, _handle: ExtensionHandle) {
        self.counters
            .consumer_unloads
            .fetch_add(1, Ordering::SeqCst);
    }
}

/// The registry an application would populate from installed components.
pub fn sample_factories() -> (HashMap<String, ExtensionRef>, SampleCounters) {
    let counters = SampleCounters::default();
    let provider: ExtensionRef = Arc::new(SampleProvider {
        manifest: ExtensionManifest::parse(PROVIDER_MANIFEST).unwrap(),
        counters: counters.clone(),
    });
    let consumer: ExtensionRef = Arc::new(SampleConsumer {
        manifest: ExtensionManifest::parse(CONSUMER_MANIFEST).unwrap(),
        counters: counters.clone(),
    });
    let mut factories = HashMap::new();
    factories.insert("acme.hello.provider".to_string(), provider);
    factories.insert("acme.report.consumer".to_string(), consumer);
    (factories, counters)
}

/// Guard the example manifests against drift: they are the documentation too.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::validate_key;

    #[test]
    fn example_manifests_are_valid() {
        for json in builtin_manifests() {
            let manifest = ExtensionManifest::parse(json).unwrap();
            for spec in &manifest.provides {
                validate_key(&spec.key).unwrap();
            }
        }
    }

    #[test]
    fn the_declarative_panel_names_a_key_it_actually_provides() {
        let manifest = ExtensionManifest::parse(PROVIDER_MANIFEST).unwrap();
        let panel = &manifest.panels[0];
        assert!(panel.is_declarative());
        assert_eq!(panel.renderer_id(), crate::view::VIEW_RENDERER);
        let spec = manifest
            .provided_spec(&panel.view)
            .expect("a panel must name a key this component provides");
        assert_eq!(spec.schema, crate::view::VIEW_SCHEMA);
    }
}
