//! The bridge: a third-party component becomes an ordinary `Component`.
//!
//! This is the entire integration with `cairn-core`. There is no new runtime
//! mechanism and no change to `Context`, `Fiber` or `Loader`:
//!
//! * `injects` → `.inject([...])`, so the core decides activation;
//! * declared values → `ctx.resolve::<HostBinding>`, so capabilities are checked;
//! * `provided` → `ctx.set(...)` (an effect whose inverse withdraws the binding);
//! * `on_unload` → `ctx.effect(|scope| scope.on_dispose(...))`.
//!
//! Paper §6.4: loading a native module is an effect on the context whose
//! inverse undoes the registrations the module introduced. That is precisely
//! the shape below; only the "load the object code" step is still in-process.

use std::collections::BTreeMap;
use std::sync::Arc;

use cairn_core::{Component, ConfigValue, Context, Key};

use crate::host::{ExtError, Extension, HostApi};
use crate::keys::intern_key;
use crate::manifest::ExtensionManifest;
use crate::value::HostBinding;

/// Build the core component for one extension. The returned `Component` is
/// cheap to clone and keeps a stable identity, so `Loader::render` will not
/// rebuild an unchanged extension on every reconciliation.
pub fn bridge_component(
    ext: Arc<dyn Extension>,
    manifest: &ExtensionManifest,
) -> Component {
    let manifest = manifest.clone();
    let name: Key = intern_key(&format!("ext:{}", manifest.name));
    let injects: Vec<Key> = manifest
        .injects
        .iter()
        .map(|spec| intern_key(&spec.key))
        .collect();

    Component::builder(name)
        .inject(injects)
        .apply(move |ctx: &Context, _config: &ConfigValue| {
            let mut declared = BTreeMap::new();
            let mut resolved = BTreeMap::new();

            for spec in &manifest.injects {
                let key = intern_key(&spec.key);
                let binding = match ctx.resolve::<HostBinding>(key) {
                    Ok(binding) => binding,
                    Err(error) => {
                        return Err(format!(
                            "{}: coeffect `{}` unresolved: {error}",
                            manifest.name, spec.key
                        )
                        .into());
                    }
                };
                if binding.schema() != spec.schema {
                    return Err(format!(
                        "{}: key `{}` expects `{}`, provider has `{}`",
                        manifest.name,
                        spec.key,
                        spec.schema,
                        binding.schema()
                    )
                    .into());
                }
                declared.insert(spec.key.clone(), spec.clone());
                resolved.insert(spec.key.clone(), binding.value());
            }

            let host = HostApi::new(declared, resolved);
            let outcome = match ext.on_load(&host) {
                Ok(outcome) => outcome,
                Err(error) => {
                    return Err(format!("{}: on_load failed: {error}", manifest.name).into());
                }
            };

            // A component may only provide what its manifest declared. Anything
            // else is a capability escalation; release the handle and fail.
            for provided in &outcome.provided {
                let Some(spec) = manifest.provided_spec(&provided.key) else {
                    ext.on_unload(outcome.handle);
                    return Err(format!(
                        "{}: provided undeclared key `{}`",
                        manifest.name, provided.key
                    )
                    .into());
                };
                if spec.schema != provided.value.schema {
                    ext.on_unload(outcome.handle);
                    return Err(format!(
                        "{}: key `{}` declares `{}` but produced `{}`",
                        manifest.name, provided.key, spec.schema, provided.value.schema
                    )
                    .into());
                }
            }

            // Each binding is an ordinary tracked effect. Dropping the fiber
            // drains them in LIFO order and restores whatever they displaced.
            for provided in &outcome.provided {
                let key = intern_key(&provided.key);
                let _ = ctx.set(
                    key,
                    HostBinding::new(
                        key,
                        provided.value.schema.clone(),
                        provided.value.payload.clone(),
                        manifest.name.clone(),
                    ),
                );
            }

            // The module's own teardown is the last inverse registered, so it
            // runs *before* the bindings are withdrawn (dependents first, per
            // Theorem 70; resources before the values that named them).
            let unload = ext.clone();
            let handle = outcome.handle;
            let _ = ctx.effect(move |scope| {
                scope.on_dispose(move || unload.on_unload(handle));
            });
            Ok(())
        })
        .build()
}

/// A load-time error type that helps callers distinguish "the component is
/// broken" from "a capability was refused".
pub fn capability_error(key: &str) -> ExtError {
    ExtError::Denied(key.to_string())
}
