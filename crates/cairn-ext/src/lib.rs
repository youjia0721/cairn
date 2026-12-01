//! # cairn-ext — the third-party component boundary
//!
//! This crate is the *boundary layer* described in `docs/EXTENSIONS.md`. It adds
//! everything a component written by somebody else needs, without changing one
//! line of `cairn-core`'s semantics:
//!
//! | Concern | Here | In the core |
//! |---------|------|-------------|
//! | Naming / versioning of keys | [`keys::intern_key`], [`manifest::KeySpec`] | `Key = &'static str` |
//! | Values crossing the boundary | [`value::ExtValue`] (schema + JSON) | `Arc<dyn Any>` |
//! | Capability mediation | [`host::HostApi`] | `Context::resolve` |
//! | Loading / unloading | [`bridge::bridge_component`] | `ctx.effect` + `Disposer` |
//! | Discovery / reconciliation | [`registry::ExtensionSet`] | `Loader::render` |
//!
//! A third-party component becomes an ordinary [`cairn_core::Component`]. At
//! runtime it is an ordinary *fiber*: it declares `inject`, installs bindings
//! with `ctx.set`, is notified when its providers change, and is withdrawn by
//! `retire()`. There is no privileged host extension point. This is exactly the
//! bridge arrangement of the paper's §6.3: "On the host side, the bridge is an
//! ordinary fiber whose capabilities can be attenuated."
//!
//! ## What this crate deliberately does not do
//!
//! It does not load code dynamically. P1 uses an in-process factory registry;
//! [`abi`] fixes the C ABI that a P2 `cdylib` / WASM loader will speak, so the
//! manifest and value protocol below stay valid when the loader changes. Nor
//! does it sandbox: an in-process component is fully trusted (paper §6.3).

pub mod abi;
pub mod bridge;
pub mod host;
pub mod keys;
pub mod manifest;
pub mod registry;
pub mod sample;
pub mod value;

pub use bridge::bridge_component;
pub use host::{ExtError, Extension, ExtensionHandle, HostApi, LoadOutcome, Provided};
pub use keys::{HOST_SNAPSHOT_KEY, HOST_SNAPSHOT_SCHEMA, intern_key, validate_key};
pub use manifest::{ExtensionManifest, KeySpec, PanelSpec};
pub use registry::{ExtensionSet, ExtensionSpec, PanelEntry, ScanReport, default_factories};
pub use value::{ExtValue, HostBinding};
