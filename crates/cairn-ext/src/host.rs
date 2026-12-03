//! The capability-mediated host view and the component contract
//! (specification §4 and §5).
//!
//! An extension never receives `&Context`. It receives a [`HostApi`] that can
//! only read keys it declared in its manifest — the paper's §6.3 capability
//! request, enforced by the bridge rather than left to the author.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::manifest::{ExtensionManifest, KeySpec};
use crate::value::ExtValue;

/// Opaque handle the extension returns from `on_load` and gets back in
/// `on_unload`. It is a `u64` so the same contract survives a C ABI or WASM
/// boundary; what it points at is entirely the extension's business.
pub type ExtensionHandle = u64;

/// One binding the component wants the host to install on its behalf.
#[derive(Clone, Debug)]
pub struct Provided {
    pub key: String,
    pub value: ExtValue,
}

#[derive(Clone, Debug)]
pub struct LoadOutcome {
    pub handle: ExtensionHandle,
    pub provided: Vec<Provided>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtError {
    /// `get` on a key the manifest did not declare (capability violation).
    Denied(String),
    /// Declared but no provider is bound.
    Missing(String),
    /// The provider's schema does not match the declared schema.
    SchemaMismatch { key: String, expected: String, found: String },
    /// The component itself failed to load.
    Failed(String),
    /// A dependency the component requires was not usable.
    Dependency(String),
}

impl fmt::Display for ExtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtError::Denied(k) => write!(f, "capability denied: `{k}` was not declared in injects"),
            ExtError::Missing(k) => write!(f, "declared key `{k}` has no binding"),
            ExtError::SchemaMismatch { key, expected, found } => {
                write!(f, "key `{key}` expects schema `{expected}`, provider has `{found}`")
            }
            ExtError::Failed(m) => write!(f, "{m}"),
            ExtError::Dependency(m) => write!(f, "dependency error: {m}"),
        }
    }
}

impl std::error::Error for ExtError {}

/// What the host lets an extension see. Values are already resolved from the
/// core's store by the bridge, so there is no path from here to `Context`.
pub struct HostApi {
    declared: BTreeMap<String, KeySpec>,
    resolved: BTreeMap<String, ExtValue>,
    /// Shared with every [`HostSnapshot`] taken from this API, so a guest that
    /// logs while unloading still lands in the same buffer.
    logs: Arc<Mutex<Vec<(u8, String)>>>,
}

/// A copy of what a guest may read, owned by the activation rather than
/// borrowed from the `on_load` stack frame.
///
/// The WASM loader used to hand the guest a raw pointer to the API for the whole
/// life of the instance. `on_load` returns, the API is dropped, and a component
/// that read a binding from `cairn_on_unload` dereferenced freed memory — an
/// access violation that only appeared in release builds, only when a cluster
/// was switched, and looked like the window vanishing. This type removes the
/// lifetime assumption: the data is owned, so it is valid for as long as the
/// instance exists.
/// Where a guest's log lines go. Shared between the API and every snapshot
/// taken from it, so teardown messages are not lost.
pub type LogSink = Arc<Mutex<Vec<(u8, String)>>>;

#[derive(Clone)]
pub struct HostSnapshot {
    declared: BTreeMap<String, KeySpec>,
    resolved: BTreeMap<String, ExtValue>,
    logs: Arc<Mutex<Vec<(u8, String)>>>,
}

impl HostSnapshot {
    pub fn get(&self, key: &str) -> Result<ExtValue, ExtError> {
        let spec = self
            .declared
            .get(key)
            .ok_or_else(|| ExtError::Denied(key.to_string()))?;
        let value = self
            .resolved
            .get(key)
            .cloned()
            .ok_or_else(|| ExtError::Missing(key.to_string()))?;
        if value.schema != spec.schema {
            return Err(ExtError::SchemaMismatch {
                key: key.to_string(),
                expected: spec.schema.clone(),
                found: value.schema,
            });
        }
        Ok(value)
    }

    pub fn log(&self, level: u8, message: impl Into<String>) {
        self.logs.lock().push((level, message.into()));
    }

    /// The buffer this snapshot logs into. Kept separately so a guest can still
    /// be heard while unloading, when the bindings are already withdrawn.
    pub fn sink(&self) -> LogSink {
        self.logs.clone()
    }
}

impl HostApi {
    pub fn new(
        declared: BTreeMap<String, KeySpec>,
        resolved: BTreeMap<String, ExtValue>,
    ) -> HostApi {
        HostApi {
            declared,
            resolved,
            logs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Read a coeffect. Undeclared reads are rejected *before* any value is
    /// consulted; a schema mismatch is rejected even when the key resolves.
    pub fn get(&self, key: &str) -> Result<ExtValue, ExtError> {
        let spec = self
            .declared
            .get(key)
            .ok_or_else(|| ExtError::Denied(key.to_string()))?;
        let value = self
            .resolved
            .get(key)
            .cloned()
            .ok_or_else(|| ExtError::Missing(key.to_string()))?;
        if value.schema != spec.schema {
            return Err(ExtError::SchemaMismatch {
                key: key.to_string(),
                expected: spec.schema.clone(),
                found: value.schema,
            });
        }
        Ok(value)
    }

    pub fn log(&self, level: u8, message: impl Into<String>) {
        self.logs.lock().push((level, message.into()));
    }

    pub fn logs(&self) -> Vec<(u8, String)> {
        self.logs.lock().clone()
    }

    /// Everything a guest may read, owned by the caller. See [`HostSnapshot`]
    /// for why this is not a reference.
    pub fn snapshot(&self) -> HostSnapshot {
        HostSnapshot {
            declared: self.declared.clone(),
            resolved: self.resolved.clone(),
            logs: self.logs.clone(),
        }
    }
}

/// The P1 in-process contract. A P2 loader will call the same three operations
/// through [`crate::abi::ExtensionExportsV1`]; the manifest, keys and values do
/// not change.
pub trait Extension: Send + Sync {
    fn manifest(&self) -> &ExtensionManifest;

    /// Called only when every declared inject resolves. Must not touch the
    /// context directly: bindings are returned, and the bridge installs them
    /// as tracked effects.
    fn on_load(&self, host: &HostApi) -> Result<LoadOutcome, ExtError>;

    /// The inverse of `on_load`. The bridge registers this through
    /// `ctx.effect(...).on_dispose(...)`, so the core guarantees it runs once,
    /// in LIFO order, before the component's bindings are withdrawn.
    fn on_unload(&self, handle: ExtensionHandle);

    /// How the loader authenticated this component's code, when it did.
    ///
    /// `None` means "this question does not apply": a host-compiled component
    /// has no file to sign. `Some` is evidence, not a promise — see
    /// [`crate::trust`] for what each verdict actually establishes.
    fn trust(&self) -> Option<&crate::trust::TrustVerdict> {
        None
    }
}

/// A convenience alias for registries.
pub type ExtensionRef = Arc<dyn Extension>;
