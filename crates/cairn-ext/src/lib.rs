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
//! ## Three loaders, one contract
//!
//! The manifest, the keys, the value schema and the lifecycle are identical
//! whichever loader opens a component; only the containment differs:
//!
//! | loader | opened by | containment | unload |
//! |---|---|---|---|
//! | in-process | `entry` factory | none — the code is the host | `on_unload` |
//! | [`native`] | `.dll` | none — the module shares the host's authority | inverses, then `on_unload`, then `FreeLibrary` |
//! | [`wasm`] | `.wasm` | linear memory only; no WASI, no imports but `cairn.*` | the instance is dropped |
//!
//! Only the WASM loader is a boundary. A `.dll` in a component directory is
//! still arbitrary machine code running as the user (paper §6.3): the ABI
//! mediates what the *host* hands over, not what the code does on its own. Do
//! not describe that loader as a sandbox, and do not treat the WASM loader as
//! an authenticity check — it bounds the damage, it does not vouch for intent.

pub mod abi;
pub mod bridge;
pub mod host;
pub mod keys;
pub mod manifest;
pub mod native;
pub mod registry;
pub mod sample;
pub mod trust;
pub mod view;
pub mod value;
pub mod wasm;

pub use bridge::bridge_component;
pub use host::{ExtError, Extension, ExtensionHandle, HostApi, LoadOutcome, Provided};
pub use keys::{HOST_SNAPSHOT_KEY, HOST_SNAPSHOT_SCHEMA, intern_key, validate_key};
pub use manifest::{ExtensionManifest, KeySpec, ModuleKind, PanelSpec};
pub use native::NativeExtension;
pub use registry::{ExtensionSet, ExtensionSpec, PanelEntry, ScanReport, default_factories};
pub use trust::{Signature, TrustKind, TrustPolicy, TrustVerdict};
pub use value::{ExtValue, HostBinding};
pub use view::{VIEW_RENDERER, VIEW_SCHEMA, ViewNode};
pub use wasm::WasmExtension;
