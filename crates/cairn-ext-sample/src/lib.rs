//! A third-party component that is *not* linked into the host.
//!
//! This crate compiles to a `cdylib` exporting exactly one symbol,
//! [`cairn_extension_v1`], as described in `crates/cairn-ext/src/abi.rs`. It
//! does the same job as the in-process `acme.hello` sample: declare a coeffect
//! in its manifest, read it through the host vtable, and publish a binding
//! through the byte protocol. The difference is that the host knows nothing
//! about it at compile time.
//!
//! Build it with `cargo build -p cairn-ext-sample`; the loader test opens
//! `target/<profile>/cairn_ext_sample.dll`.

use std::sync::atomic::{AtomicU64, Ordering};

use cairn_ext::abi::{
    ABI_VERSION, EXT_ERR_ABI, EXT_ERR_BUFFER_TOO_SMALL, EXT_ERR_FAILED, ExtensionExportsV1,
    HostVtableV1,
};
use cairn_ext::host::ExtensionHandle;
use serde_json::json;

const SNAPSHOT_KEY: &str = "cairn.host/cluster-snapshot@1";
const GREETING_KEY: &str = "acme.native/greeting@1";
const GREETING_SCHEMA: &str = "acme.native/greeting.v1";

static LOADS: AtomicU64 = AtomicU64::new(0);
static UNLOADS: AtomicU64 = AtomicU64::new(0);
static INVERSE_RUNS: AtomicU64 = AtomicU64::new(0);

/// Everything the component owns while active. The handle is a pointer to this
/// box, which is exactly what the ABI allows: the host treats it as opaque.
struct State {
    /// Kept only to prove the box really belongs to this component; the host
    /// never looks inside it.
    #[allow(dead_code)]
    bindings: Vec<u8>,
}

/// Registered through `track`. Runs before `on_unload`, while this module is
/// still resident — which is why the function pointer in it is still valid.
extern "C" fn release_token(_token: u64) {
    INVERSE_RUNS.fetch_add(1, Ordering::SeqCst);
}

/// Ask the host for a value, using the size-query protocol.
fn host_get(host: &HostVtableV1, key: &str) -> Result<Vec<u8>, i32> {
    let needed = (host.get)(
        host.host_ctx,
        key.as_ptr(),
        key.len(),
        std::ptr::null_mut(),
        0,
    );
    if needed < 0 {
        return Err(needed);
    }
    let mut buffer = vec![0u8; needed as usize];
    let written = (host.get)(
        host.host_ctx,
        key.as_ptr(),
        key.len(),
        buffer.as_mut_ptr(),
        buffer.len(),
    );
    if written < 0 {
        return Err(written);
    }
    buffer.truncate(written as usize);
    Ok(buffer)
}

fn build_bindings(host: &HostVtableV1) -> Result<(Vec<u8>, String), i32> {
    let raw = host_get(host, SNAPSHOT_KEY)?;
    let snapshot: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| EXT_ERR_FAILED)?;
    let objects = snapshot
        .get("objects")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);

    let greeting = format!("hello from a native component ({objects} objects)");
    let message = format!("native module: {greeting}");
    (host.log)(
        host.host_ctx,
        1,
        message.as_ptr(),
        message.len(),
    );

    let bindings = json!([{
        "key": GREETING_KEY,
        "schema": GREETING_SCHEMA,
        "payload": {
            "message": greeting,
            "objects": objects,
            "loads": LOADS.load(Ordering::SeqCst),
        }
    }]);
    let bytes = serde_json::to_vec(&bindings).map_err(|_| EXT_ERR_FAILED)?;
    Ok((bytes, greeting))
}

extern "C" fn on_load(
    host: *const HostVtableV1,
    manifest_ptr: *const u8,
    manifest_len: usize,
    out_handle: *mut ExtensionHandle,
    out_ptr: *mut u8,
    out_cap: usize,
) -> i32 {
    // A panic must never unwind into the host: across `extern "C"` that is
    // undefined behaviour. Catching here is part of the component's contract.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if host.is_null() || out_handle.is_null() {
            return EXT_ERR_FAILED;
        }
        if manifest_len > 0 && manifest_ptr.is_null() {
            return EXT_ERR_FAILED;
        }
        let host = unsafe { &*host };
        if host.abi_version != ABI_VERSION {
            return EXT_ERR_ABI;
        }
        // This sample has no configuration; a real component would parse the
        // manifest bytes. They are borrowed for this call only.
        let _ = manifest_len;

        let (bindings, _) = match build_bindings(host) {
            Ok(parts) => parts,
            Err(status) => return status,
        };

        // Size query: report what is needed, touch nothing.
        if out_cap == 0 {
            return bindings.len() as i32;
        }
        if out_cap < bindings.len() {
            return EXT_ERR_BUFFER_TOO_SMALL;
        }

        let state = Box::new(State {
            bindings: bindings.clone(),
        });
        // The handle *is* the box: the host only ever passes it back, so a
        // pointer is the cheapest correct answer and needs no side table.
        let handle = Box::into_raw(state) as u64;
        unsafe {
            std::ptr::copy_nonoverlapping(bindings.as_ptr(), out_ptr, bindings.len());
            *out_handle = handle;
        }
        (host.track)(host.host_ctx, release_token, handle);
        LOADS.fetch_add(1, Ordering::SeqCst);
        bindings.len() as i32
    }));
    match result {
        Ok(status) => status,
        Err(_) => EXT_ERR_FAILED,
    }
}

extern "C" fn on_unload(handle: ExtensionHandle) {
    UNLOADS.fetch_add(1, Ordering::SeqCst);
    // The handle is the box we handed out in `on_load`. Reclaiming it here is
    // the component's own inverse; the host only guarantees that this runs
    // exactly once per successful load.
    if handle != 0 {
        let _ = unsafe { Box::from_raw(handle as *mut State) };
    }
}

static EXPORTS: ExtensionExportsV1 = ExtensionExportsV1 {
    abi_version: ABI_VERSION,
    on_load,
    on_unload,
};

/// The one symbol the loader looks up.
#[unsafe(no_mangle)]
pub extern "C" fn cairn_extension_v1() -> *const ExtensionExportsV1 {
    &EXPORTS
}

/// Not part of the ABI: lets the loader test assert that activation really
/// happened inside this module, and that inverses ran before `on_unload`.
#[unsafe(no_mangle)]
pub extern "C" fn cairn_sample_stats(out: *mut u64) -> i32 {
    if out.is_null() {
        return EXT_ERR_FAILED;
    }
    unsafe {
        *out = LOADS.load(Ordering::SeqCst);
        *out.add(1) = UNLOADS.load(Ordering::SeqCst);
        *out.add(2) = INVERSE_RUNS.load(Ordering::SeqCst);
    }
    0
}
