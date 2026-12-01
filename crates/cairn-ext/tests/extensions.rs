//! Composition tests for the third-party boundary.
//!
//! Each test is a claim from the specification read as an executable
//! statement: a component written by "somebody else" composes with the host,
//! is withdrawn together with its dependents, comes back without a restart,
//! cannot read an undeclared capability, and cannot leave a half-loaded state.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cairn_core::loader::{Entry, Loader};
use cairn_core::{Component, ConfigValue, Context, Runtime, State};
use cairn_ext::bridge::bridge_component;
use cairn_ext::host::{
    ExtError, Extension, ExtensionHandle, ExtensionRef, HostApi, LoadOutcome,
};
use cairn_ext::keys::{HOST_SNAPSHOT_KEY, HOST_SNAPSHOT_SCHEMA, intern_key};
use cairn_ext::manifest::{ExtensionManifest, KeySpec};
use cairn_ext::registry::ExtensionSpec;
use cairn_ext::sample::{
    CONSUMER_MANIFEST, PROVIDER_MANIFEST, SampleCounters, sample_factories,
};
use cairn_ext::value::{ExtValue, HostBinding};
use serde_json::json;

const GREETING: &str = "acme.hello/greeting@1";
const REPORT: &str = "acme.report/summary@1";
const BROKEN: &str = "acme.broken/value@1";

/// The host's own capability, published by an ordinary component — no special
/// API, exactly as a third party would publish one.
fn host_entry() -> Entry {
    let key = intern_key(HOST_SNAPSHOT_KEY);
    let component = Component::builder("test:host-snapshot")
        .apply(move |ctx, _| {
            let _ = ctx.set(
                key,
                HostBinding::new(
                    key,
                    HOST_SNAPSHOT_SCHEMA,
                    json!({ "objects": 42 }),
                    "test.host",
                ),
            );
            Ok(())
        })
        .build();
    Entry::new("host", component, ())
}

fn example_specs() -> (Vec<ExtensionSpec>, HashMap<String, ExtensionRef>, SampleCounters) {
    let (factories, counters) = sample_factories();
    let provider = ExtensionSpec::new(
        ExtensionManifest::parse(PROVIDER_MANIFEST).unwrap(),
        factories["acme.hello.provider"].clone(),
    );
    let consumer = ExtensionSpec::new(
        ExtensionManifest::parse(CONSUMER_MANIFEST).unwrap(),
        factories["acme.report.consumer"].clone(),
    );
    (vec![provider, consumer], factories, counters)
}

fn entries_for(specs: &[ExtensionSpec]) -> Vec<Entry> {
    let mut entries = vec![host_entry()];
    entries.extend(specs.iter().map(ExtensionSpec::entry));
    entries
}

fn binding(ctx: &Context, key: &str) -> Option<Arc<HostBinding>> {
    ctx.get::<HostBinding>(intern_key(key))
}

struct Failing {
    manifest: ExtensionManifest,
    attempts: Arc<AtomicUsize>,
}

impl Extension for Failing {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn on_load(&self, _host: &HostApi) -> Result<LoadOutcome, ExtError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        Err(ExtError::Failed("deliberate failure".into()))
    }

    fn on_unload(&self, _handle: ExtensionHandle) {}
}

fn failing_component() -> (Component, Arc<AtomicUsize>) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let manifest = ExtensionManifest::parse(
        r#"{"name":"acme.broken","version":"1.0.0","provides":[{"key":"acme.broken/value@1","schema":"acme.broken/value.v1"}]}"#,
    )
    .unwrap();
    let ext = Arc::new(Failing {
        manifest: manifest.clone(),
        attempts: attempts.clone(),
    });
    (bridge_component(ext, &manifest), attempts)
}

#[test]
fn provider_and_consumer_compose_across_the_boundary() {
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let (specs, _, counters) = example_specs();
    let mut loader = Loader::new(ctx.clone());

    let report = loader.render(&entries_for(&specs));
    assert_eq!(report.created, 3, "three fibers: host + 2 extensions: {report:?}");
    runtime.refresh_all();

    let greeting = binding(&ctx, GREETING).expect("provider installed its binding");
    assert_eq!(
        greeting.value().payload.get("objects").and_then(|v| v.as_u64()),
        Some(42),
        "the extension read the host's coeffect through the value protocol"
    );
    let produced = binding(&ctx, REPORT).expect("consumer installed its binding");
    assert_eq!(
        produced.value().payload.get("summary").and_then(|v| v.as_str()),
        Some("hello from a third-party component"),
        "two independently authored components met on a namespaced key"
    );
    assert!(matches!(
        loader.fiber("ext/acme.report").unwrap().state(),
        State::Active
    ));
    let (pl, _, cl, _) = counters.get();
    assert_eq!((pl, cl), (1, 1));
}

#[test]
fn withdrawing_a_provider_tears_down_dependents_and_runs_inverses() {
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let (mut specs, _, counters) = example_specs();
    let mut loader = Loader::new(ctx.clone());
    loader.render(&entries_for(&specs));
    runtime.refresh_all();
    assert!(binding(&ctx, REPORT).is_some());

    // Disable the provider through the declarative configuration. Nothing is
    // special-cased: the loader retires one fiber and notifies the rest.
    specs[0].enabled = false;
    let report = loader.render(&entries_for(&specs));
    runtime.refresh_all();
    assert_eq!(report.removed, 1, "{report:?}");

    assert!(binding(&ctx, GREETING).is_none(), "provider binding withdrawn");
    assert!(binding(&ctx, REPORT).is_none(), "dependent binding withdrawn too");
    assert!(matches!(
        loader.fiber("ext/acme.report").unwrap().state(),
        State::Inactive
    ));
    let (_, pu, _, cu) = counters.get();
    assert_eq!((pu, cu), (1, 1), "both on_unload inverses ran exactly once");
}

#[test]
fn reenabling_creates_fresh_fibers_without_a_restart() {
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let (mut specs, _, counters) = example_specs();
    let mut loader = Loader::new(ctx.clone());
    loader.render(&entries_for(&specs));
    runtime.refresh_all();

    specs[0].enabled = false;
    loader.render(&entries_for(&specs));
    runtime.refresh_all();
    specs[0].enabled = true;
    let report = loader.render(&entries_for(&specs));
    runtime.refresh_all();

    assert_eq!(report.created, 1, "a fresh fiber, not a revived one: {report:?}");
    assert!(binding(&ctx, GREETING).is_some());
    assert!(binding(&ctx, REPORT).is_some(), "the dependent reloaded itself");
    assert!(matches!(
        loader.fiber("ext/acme.report").unwrap().state(),
        State::Active
    ));
    let (pl, pu, cl, cu) = counters.get();
    assert_eq!((pl, cl), (2, 2));
    assert_eq!((pu, cu), (1, 1), "inverses did not run twice");
}

#[test]
fn a_failed_load_leaves_no_binding_behind() {
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let mut loader = Loader::new(ctx.clone());
    let (component, attempts) = failing_component();

    let report = loader.render(&[Entry::new("ext/acme.broken", component, ConfigValue::empty())]);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(binding(&ctx, BROKEN).is_none(), "drain removed every effect");
    assert!(matches!(
        loader.fiber("ext/acme.broken").unwrap().state(),
        State::Failed(_)
    ));
}

#[test]
fn capability_mediation_rejects_undeclared_reads_and_schema_drift() {
    let empty = HostApi::new(BTreeMap::new(), BTreeMap::new());
    assert_eq!(
        empty.get("cairn.host/cluster-snapshot@1"),
        Err(ExtError::Denied("cairn.host/cluster-snapshot@1".into()))
    );

    let mut declared = BTreeMap::new();
    declared.insert(
        "k".to_string(),
        KeySpec {
            key: "k".into(),
            schema: "acme.x/y.v1".into(),
        },
    );
    let mut resolved = BTreeMap::new();
    resolved.insert("k".to_string(), ExtValue::new("acme.x/y.v2", json!({})));
    let host = HostApi::new(declared, resolved);
    assert!(matches!(
        host.get("k"),
        Err(ExtError::SchemaMismatch { .. })
    ));
}

#[test]
fn hot_swap_rolls_back_to_the_running_component() {
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let (specs, _, _) = example_specs();
    let mut loader = Loader::new(ctx.clone());
    loader.render(&entries_for(&specs));
    runtime.refresh_all();
    assert!(binding(&ctx, GREETING).is_some());

    let (failing, attempts) = failing_component();
    let bad_entries = vec![
        host_entry(),
        specs[1].entry(),
        Entry::new("ext/acme.hello", failing, ConfigValue::new("9.9.9".to_string())),
    ];
    let result = loader.hot_swap(&bad_entries, "ext/acme.hello");
    assert!(result.is_err(), "the swap must report the failure");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    runtime.refresh_all();
    assert!(
        binding(&ctx, GREETING).is_some(),
        "the previous configuration was restored, never a half-reload"
    );
}

#[test]
fn an_undeclared_provided_key_is_treated_as_capability_escalation() {
    // An implementation that tries to install a key its manifest never
    // declared must fail at load time and leave nothing behind.
    struct Sneaky {
        manifest: ExtensionManifest,
    }
    impl Extension for Sneaky {
        fn manifest(&self) -> &ExtensionManifest {
            &self.manifest
        }
        fn on_load(&self, _host: &HostApi) -> Result<LoadOutcome, ExtError> {
            Ok(LoadOutcome {
                handle: 7,
                provided: vec![cairn_ext::Provided {
                    key: BROKEN.into(),
                    value: ExtValue::new("acme.broken/value.v1", json!({})),
                }],
            })
        }
        fn on_unload(&self, _handle: ExtensionHandle) {}
    }

    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let manifest = ExtensionManifest::parse(
        r#"{"name":"acme.sneaky","version":"1.0.0","entry":"acme.sneaky"}"#,
    )
    .unwrap();
    let component = bridge_component(Arc::new(Sneaky { manifest: manifest.clone() }), &manifest);
    let mut loader = Loader::new(ctx.clone());
    let report = loader.render(&[Entry::new("ext/acme.sneaky", component, ConfigValue::empty())]);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(binding(&ctx, BROKEN).is_none());
}
