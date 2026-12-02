//! The stable ABI contract (specification §7).
//!
//! This is the C representation shared by every component that is not compiled
//! into the host. [`crate::native`] calls it across a `.dll` boundary; the WASM
//! loader in [`crate::wasm`] keeps the same manifest, keys and byte protocol but
//! passes them through linear memory instead of pointers, because a WASM module
//! has no address space in common with the host. A third-party author therefore
//! writes against one contract and chooses the containment they need.
//!
//! The rules below are part of the contract, not implementation details:
//!
//! * **Size query.** Both buffer-taking calls (`get`, `on_load`) are called
//!   first with `out_cap == 0`. The callee must answer with the number of bytes
//!   it needs and must not write anything or perform side effects. The host
//!   then allocates exactly that much and calls again. A call with a non-zero
//!   capacity that is still too small returns [`EXT_ERR_BUFFER_TOO_SMALL`].
//! * **Borrowed inputs only.** `manifest_ptr` and the key pointer are valid for
//!   the duration of the call, are not NUL terminated, and must be copied if
//!   retained.
//! * **Vtable lifetime.** `HostVtableV1` and its `host_ctx` are valid only for
//!   the duration of `on_load`. A component that needs a value later must have
//!   copied it during the call.
//! * **Inverses before unload.** Every callback registered through `track` is
//!   invoked, in reverse order, before the host calls `on_unload`, and the
//!   library stays loaded until `on_unload` returns. The inverse's function
//!   pointer is therefore always valid when it runs.
//! * **No unwinding.** A panic must not cross the boundary; the module catches
//!   its own panics. Unwinding out of an `extern "C"` function is undefined
//!   behaviour.
//!
//! Nothing in this module allocates or owns memory: the host owns every buffer,
//! and the component owns everything it puts inside them.

use std::ffi::c_void;

use crate::host::ExtensionHandle;

pub const ABI_VERSION: u32 = 1;
pub const ENTRY_SYMBOL: &str = "cairn_extension_v1";

/// Status codes. Negative values are failures; `get` returns the number of
/// bytes written, or a negative status.
pub const EXT_OK: i32 = 0;
pub const EXT_ERR_ABI: i32 = -1;
pub const EXT_ERR_DENIED: i32 = -2;
pub const EXT_ERR_MISSING: i32 = -3;
pub const EXT_ERR_SCHEMA: i32 = -4;
pub const EXT_ERR_FAILED: i32 = -5;
pub const EXT_ERR_BUFFER_TOO_SMALL: i32 = -6;

/// Host-provided vtable. `host_ctx` is opaque to the component; the host owns
/// it and guarantees it stays alive for the component's whole activation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostVtableV1 {
    pub abi_version: u32,
    pub host_ctx: *const c_void,
    /// Read `key` into `out`. With `out_cap == 0` this is a size query: return
    /// the number of bytes required and write nothing. Otherwise return the
    /// number of bytes written, or a negative status.
    pub get: extern "C" fn(
        host_ctx: *const c_void,
        key_ptr: *const u8,
        key_len: usize,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> i32,
    /// Emit a diagnostic line.
    pub log: extern "C" fn(host_ctx: *const c_void, level: i32, ptr: *const u8, len: usize),
    /// Register a resource whose inverse the host will run on unload.
    /// Returns an opaque resource handle; `0` means registration failed.
    pub track: extern "C" fn(
        host_ctx: *const c_void,
        inverse: extern "C" fn(u64),
        token: u64,
    ) -> u64,
}

/// What a dynamic component exports. The manifest stays a JSON file on disk,
/// so there is no need to marshal Rust types across the boundary.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExtensionExportsV1 {
    pub abi_version: u32,
    /// `manifest_json` describes the desired configuration; the component
    /// returns its opaque handle in `out_handle` and the provided bindings as
    /// a JSON array of `{key, schema, payload}` in `out_ptr`.
    ///
    /// With `out_cap == 0` this is a size query: set `out_handle`, return the
    /// required byte count, write nothing and perform no side effects. The host
    /// calls again with a buffer of exactly that size.
    pub on_load: extern "C" fn(
        host: *const HostVtableV1,
        manifest_ptr: *const u8,
        manifest_len: usize,
        out_handle: *mut ExtensionHandle,
        out_ptr: *mut u8,
        out_cap: usize,
    ) -> i32,
    /// The inverse of `on_load`: drop everything associated with `handle`.
    pub on_unload: extern "C" fn(handle: ExtensionHandle),
}

/// The signature of the symbol named by [`ENTRY_SYMBOL`].
pub type EntryPointV1 = unsafe extern "C" fn() -> *const ExtensionExportsV1;
