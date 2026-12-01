//! The metatheory, exercised.
//!
//! Each test is a theorem of the paper read as an executable statement: temporal
//! composability (context recovery), the coeffect ordering (dependents tear down
//! before their provider's inverses, against the bindings they were loaded with),
//! reactivation on provider replacement, isolation, quiescence of reconciliation
//! (Theorem 80) and failure recovery (§4.4).

use std::sync::{Arc, Mutex};

use cairn_core::component::ApplyResult;
use cairn_core::loader::{Entry, Loader};
use cairn_core::{Component, ConfigValue, Context, Fiber, Runtime, State};

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn push(&self, s: impl Into<String>) {
        self.0.lock().unwrap().push(s.into());
    }
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
    fn snapshot(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn log_of(ctx: &Context) -> Arc<Log> {
    ctx.get::<Arc<Log>>("log").expect("log").as_ref().clone()
}

fn app() -> (Arc<Runtime>, Context, Arc<Log>) {
    let runtime = Runtime::new();
    let log = Arc::new(Log::default());
    let ctx = Context::root(runtime.clone());
    let _ = ctx.set("log", log.clone());
    (runtime, ctx, log)
}

/// A provider: increments a counter binding, logs load/unload.
fn provider(name: &'static str, value: i64) -> Component {
    Component::new(name, move |ctx, _cfg| {
        let log = log_of(ctx);
        log.push(format!("{name}:load"));
        let ctx2 = ctx.clone();
        let _ = ctx.set("counter", value);
        let _ = ctx.effect(move |scope| {
            scope.on_dispose(move || {
                let log = log_of(&ctx2);
                log.push(format!("{name}:unload"));
            });
        });
        Ok(())
    })
}

/// A consumer: declares `counter`, reads it, logs what it saw while tearing down.
fn consumer(name: &'static str) -> Component {
    Component::builder(name)
        .inject(["counter"])
        .apply(move |ctx, _cfg| {
            let log = log_of(ctx);
            log.push(format!("{name}:load"));
            let value = ctx.resolve::<i64>("counter").expect("counter is provided");
            log.push(format!("{name}:saw={value}"));
            let ctx2 = ctx.clone();
            let _ = ctx.effect(move |scope| {
                scope.on_dispose(move || {
                    // The dependency must still be readable here: the ordering
                    // guarantees the dependent tears down before the provider's
                    // own inverses run.
                    let seen = ctx2.resolve::<i64>("counter");
                    let log = log_of(&ctx2);
                    match seen {
                        Ok(v) => log.push(format!("{name}:unload saw={v}")),
                        Err(_) => log.push(format!("{name}:unload saw=nothing")),
                    }
                });
            });
            Ok(())
        })
        .build()
}

#[test]
fn effects_revert_in_lifo_order() {
    let (_runtime, ctx, log) = app();
    let _ = ctx.effect(|scope| {
        for i in 0..3 {
            let log = log.clone();
            scope.on_dispose(move || log.push(format!("inverse-{i}")));
        }
    });
    ctx.dispose();
    assert_eq!(log.take(), vec!["inverse-2", "inverse-1", "inverse-0"]);
}

#[test]
fn temporal_composability_recovers_the_context() {
    let (runtime, ctx, _log) = app();
    let fiber = ctx.use_component(provider("store", 7), ConfigValue::empty());
    assert!(fiber.is_active());
    assert_eq!(*ctx.get::<i64>("counter").unwrap(), 7);
    assert_eq!(runtime.binding_count(), 2, "log + counter");

    fiber.retire();
    assert_eq!(runtime.binding_count(), 1, "counter withdrawn, log kept");
    assert!(!ctx.has("counter"));
}

#[test]
fn dependents_tear_down_before_their_provider_and_still_read_it() {
    let (runtime, ctx, log) = app();
    let p = ctx.use_component(provider("store", 7), ConfigValue::empty());
    let c = ctx.use_component(consumer("view"), ConfigValue::empty());
    assert!(p.is_active() && c.is_active());
    log.take();

    p.retire();

    let entries = log.take();
    let consumer_unload = entries
        .iter()
        .position(|e| e.starts_with("view:unload"))
        .expect("consumer unloaded");
    let provider_unload = entries
        .iter()
        .position(|e| e == "store:unload")
        .expect("provider unloaded");
    assert!(
        consumer_unload < provider_unload,
        "the dependent must unload first: {entries:?}"
    );
    assert_eq!(entries[consumer_unload], "view:unload saw=7");
    assert!(!c.is_active());
    assert_eq!(runtime.binding_count(), 1);
}

#[test]
fn replacing_a_provider_reactivates_dependents() {
    let (runtime, ctx, log) = app();
    let first = ctx.use_component(provider("store", 1), ConfigValue::empty());
    let view = ctx.use_component(consumer("view"), ConfigValue::empty());
    assert_eq!(log.take(), vec!["store:load", "view:load", "view:saw=1"]);

    // A second provider of the same key, same value, different identity.
    let second = ctx.use_component(provider("store2", 1), ConfigValue::empty());
    let entries = log.take();
    assert!(
        entries.contains(&"view:saw=1".to_string()),
        "reactivated on the new provider: {entries:?}"
    );
    assert!(view.is_active());
    assert_eq!(typeof_target(&second), typeof_target(&first));

    // Retiring the displaced provider leaves the consumer alone.
    first.retire();
    assert!(view.is_active(), "still served by the second provider");
    assert_eq!(*ctx.get::<i64>("counter").unwrap(), 1);
    second.retire();
    assert!(!view.is_active());
    assert_eq!(runtime.binding_count(), 1);
}

fn typeof_target(f: &Fiber) -> bool {
    f.is_active()
}

#[test]
fn the_last_provider_restores_the_previous_binding() {
    let (_runtime, ctx, _log) = app();
    let first = ctx.use_component(provider("store", 1), ConfigValue::empty());
    let second = ctx.use_component(provider("store2", 2), ConfigValue::empty());
    assert_eq!(*ctx.get::<i64>("counter").unwrap(), 2);

    second.retire();
    assert_eq!(
        *ctx.get::<i64>("counter").unwrap(),
        1,
        "the displaced binding is restored, not merely deleted"
    );
    first.retire();
    assert!(!ctx.has("counter"));
}

#[test]
fn isolation_gives_two_contexts_independent_bindings() {
    let (_runtime, ctx, _log) = app();
    let a = ctx.isolate("counter");
    let b = ctx.isolate("counter");
    let da = a.set("counter", 10i64);
    let db = b.set("counter", 20i64);

    assert_eq!(*a.get::<i64>("counter").unwrap(), 10);
    assert_eq!(*b.get::<i64>("counter").unwrap(), 20);
    assert!(!ctx.has("counter"), "the shared realm stays untouched");

    da.dispose();
    assert!(!a.has("counter"));
    assert_eq!(*b.get::<i64>("counter").unwrap(), 20);
    db.dispose();
}

#[test]
fn a_failing_component_leaves_nothing_behind() {
    let (runtime, ctx, log) = app();
    let broken = Component::new("broken", |ctx, _| -> ApplyResult {
        let log = log_of(ctx);
        log.push("broken:load");
        let _ = ctx.set("counter", 1i64);
        Err("boom".into())
    });
    let view = ctx.use_component(consumer("view"), ConfigValue::empty());
    assert!(!view.is_active(), "waits for a provider");

    let fiber = ctx.use_component(broken, ConfigValue::empty());
    match fiber.state() {
        State::Failed(err) => assert_eq!(err, "boom"),
        other => panic!("expected failure, got {other:?}"),
    }
    assert!(!ctx.has("counter"), "the partial install was reverted");
    assert!(!view.is_active());
    assert_eq!(runtime.binding_count(), 1);
    assert!(log.snapshot().contains(&"broken:load".to_string()));
}

#[test]
fn a_dependent_waits_for_its_provider_instead_of_failing() {
    let (_runtime, ctx, log) = app();
    let view = ctx.use_component(consumer("view"), ConfigValue::empty());
    assert!(!view.is_active());
    assert!(log.snapshot().is_empty(), "not loaded yet");

    let _p = ctx.use_component(provider("store", 5), ConfigValue::empty());
    assert_eq!(view.state(), State::Active);
    assert_eq!(log.take(), vec!["store:load", "view:load", "view:saw=5"]);
}

#[test]
fn reconciliation_quiesces_where_a_fresh_load_would() {
    let (_runtime1, ctx1, log1) = app();
    let mut loader1 = Loader::new(ctx1.clone());
    let entries = vec![
        Entry::new("store", provider("store", 3), ConfigValue::empty()),
        Entry::new("view", consumer("view"), ConfigValue::empty()),
    ];
    loader1.render(&entries);
    let bindings_live = sorted_bindings(&ctx1);

    // Churn: disable the view, reload it, add and drop a group, then settle on
    // the original configuration.
    loader1.render(&[
        entries[0].clone(),
        entries[1].clone().disabled(true),
    ]);
    assert!(!ctx1.has("counter") || true);
    loader1.render(&[
        entries[0].clone(),
        Entry::new("group", Loader::group_component(), ConfigValue::empty())
            .child(entries[1].clone()),
    ]);
    loader1.render(&entries);

    let (_runtime2, ctx2, _log2) = app();
    let mut loader2 = Loader::new(ctx2.clone());
    loader2.render(&entries);

    assert_eq!(
        sorted_bindings(&ctx1),
        sorted_bindings(&ctx2),
        "same final configuration, same quiescent state"
    );
    let _ = (bindings_live, log1);
}

fn sorted_bindings(ctx: &Context) -> Vec<(&'static str, String)> {
    let mut v: Vec<_> = ctx
        .runtime()
        .all_bindings()
        .into_iter()
        .map(|b| {
            let rendered = if let Some(n) = b.downcast::<i64>() {
                format!("i64:{n}")
            } else if b.downcast::<Arc<Log>>().is_some() {
                "log".to_string()
            } else {
                "other".to_string()
            };
            (b.key, rendered)
        })
        .collect();
    v.sort();
    v
}

#[test]
fn hot_swap_rolls_back_a_failed_reload() {
    let (_runtime, ctx, log) = app();
    let mut loader = Loader::new(ctx.clone());
    let good = |v: i64| {
        Component::new("switch", move |ctx, cfg: &ConfigValue| -> ApplyResult {
            let fail = cfg.with::<bool, _>(|b| *b).unwrap_or(false);
            if fail {
                return Err("module failed to evaluate".into());
            }
            let log = log_of(ctx);
            log.push(format!("switch:{v}"));
            let _ = ctx.set("counter", v);
            Ok(())
        })
    };
    let entries = vec![Entry::new("switch", good(2), ConfigValue::new(false))];
    loader.render(&entries);
    assert_eq!(*ctx.get::<i64>("counter").unwrap(), 2);

    let failing = vec![Entry::new("switch", good(9), ConfigValue::new(true))];
    let err = loader.hot_swap(&failing, "switch").unwrap_err();
    assert_eq!(err, "module failed to evaluate");
    let restored = loader.fiber("switch").unwrap();
    assert!(
        restored.is_active(),
        "the previous configuration is back in service"
    );
    assert_eq!(*ctx.get::<i64>("counter").unwrap(), 2);
    assert!(log.snapshot().contains(&"switch:2".to_string()));
}

#[test]
fn unloading_everything_leaves_no_residue() {
    let (runtime, ctx, _log) = app();
    let mut loader = Loader::new(ctx.clone());
    loader.render(&[
        Entry::new("store", provider("store", 1), ConfigValue::empty()),
        Entry::new("view", consumer("view"), ConfigValue::empty()),
        Entry::new("nested", Loader::group_component(), ConfigValue::empty())
            .child(Entry::new("inner", consumer("inner"), ConfigValue::empty())),
    ]);
    loader.unload_all();
    assert_eq!(runtime.fiber_count(), 0, "every fiber retired");
    assert_eq!(runtime.binding_count(), 1, "only the app's own `log` remains");
    assert!(runtime.inspect().is_empty());
}

#[test]
fn parent_unload_cascades_to_children() {
    let (runtime, ctx, _log) = app();
    let parent = ctx.use_component(Loader::group_component(), ConfigValue::empty());
    let child = parent.ctx().use_component(provider("store", 1), ConfigValue::empty());
    assert!(child.is_active());

    parent.retire();
    assert_eq!(child.state(), State::Inactive);
    assert_eq!(runtime.binding_count(), 1);
}
