//! An example Cairn component, compiled to WebAssembly.
//!
//! Build it with:
//!
//! ```text
//! rustup target add wasm32-unknown-unknown
//! cargo build --release --target wasm32-unknown-unknown
//! ```
//!
//! and copy `target/wasm32-unknown-unknown/release/cairn_wasm_hello.wasm` next
//! to `manifest.json` as `component.wasm`. Nothing else is required: the crate
//! has no dependencies, and the host ABI is four exports and two imports.
//!
//! ## What it demonstrates
//!
//! * Reading a declared capability (`cairn.host/cluster-snapshot@1`) through the
//!   `cairn.host_get` import, with the same two-pass size query the native ABI
//!   uses.
//! * Being *refused* for a key the manifest never declared. The status comes
//!   back as [`EXT_ERR_DENIED`] and is reported in this component's own value,
//!   so the refusal is visible in the UI rather than only in a log.
//! * Returning bindings as JSON on the second `cairn_on_load` pass only.
//!
//! ## What it cannot do
//!
//! Anything not granted by an import. There is no WASI in the host's linker, so
//! `std::fs`, sockets and threads would fail to link or to instantiate. That is
//! the point of the WASM loader: the component's authority is the import list.

/// Must match `cairn_ext::abi::ABI_VERSION` in the host.
const ABI_VERSION: i32 = 1;

const PROVIDED_KEY: &str = "acme.wasm-hello/greeting@1";
const PROVIDED_SCHEMA: &str = "acme.wasm-hello/greeting.v1";
/// Declared in `manifest.json`; the read succeeds.
const DECLARED_KEY: &str = "cairn.host/cluster-snapshot@1";
/// Deliberately *not* declared; the host must refuse it.
const UNDECLARED_KEY: &str = "cairn.host/secret@1";

const EXT_ERR_BUFFER_TOO_SMALL: i32 = -6;
/// No host is attached: what an import returns during teardown.
const EXT_ERR_MISSING: i32 = -3;

#[link(wasm_import_module = "cairn")]
unsafe extern "C" {
    /// `(key_ptr, key_len, out_ptr, out_cap) -> bytes written or negative status`.
    /// With `out_cap == 0` it returns the size it needs and writes nothing.
    fn host_get(key_ptr: *const u8, key_len: usize, out_ptr: *mut u8, out_cap: usize) -> i32;
    fn host_log(level: i32, ptr: *const u8, len: usize);
}

/// Read one key. Returns the host status and, if positive, the payload bytes.
fn read_key(key: &str) -> (i32, Vec<u8>) {
    // SAFETY: `key` outlives the call; the host copies what it needs.
    unsafe {
        let needed = host_get(key.as_ptr(), key.len(), std::ptr::null_mut(), 0);
        if needed < 0 {
            return (needed, Vec::new());
        }
        let mut buffer = vec![0u8; needed as usize];
        let written = host_get(
            key.as_ptr(),
            key.len(),
            buffer.as_mut_ptr(),
            buffer.len(),
        );
        if written < 0 {
            return (written, Vec::new());
        }
        buffer.truncate(written as usize);
        (written, buffer)
    }
}

fn log(message: &str) {
    // SAFETY: the slice is valid for the duration of the call.
    unsafe { host_log(3, message.as_ptr(), message.len()) }
}

/// The bindings JSON. Rebuilt on both passes: the values it reports are
/// deterministic, which is what lets the size query be side-effect free.
fn reply(manifest_len: usize) -> String {
    let (status, payload) = read_key(DECLARED_KEY);
    let snapshot_bytes = if status >= 0 { payload.len() } else { 0 };
    let (denied, _) = read_key(UNDECLARED_KEY);
    format!(
        concat!(
            r#"[{{"key":"{}","schema":"{}","payload":{{"#,
            r#""greeting":"hello from a sandbox","#,
            r#""snapshot_bytes":{},"#,
            r#""undeclared_read":{},"#,
            r#""manifest_bytes":{}"#,
            r#"}}}}]"#
        ),
        PROVIDED_KEY, PROVIDED_SCHEMA, snapshot_bytes, denied, manifest_len
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn cairn_abi_version() -> i32 {
    ABI_VERSION
}

/// Reserve `len` bytes and return their offset. The allocation is intentionally
/// never freed: the instance owns it, and dropping the instance releases the
/// whole linear memory. A component with a real allocator can do better.
#[unsafe(no_mangle)]
pub extern "C" fn cairn_alloc(len: i32) -> i32 {
    if len <= 0 {
        return 0;
    }
    let mut buffer = vec![0u8; len as usize];
    let offset = buffer.as_mut_ptr() as i32;
    std::mem::forget(buffer);
    offset
}

#[unsafe(no_mangle)]
pub extern "C" fn cairn_on_load(
    manifest_ptr: *const u8,
    manifest_len: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> i32 {
    // The manifest is borrowed; a real component would parse it here.
    let manifest_len = if manifest_ptr.is_null() { 0 } else { manifest_len };
    let reply = reply(manifest_len);

    if out_cap == 0 {
        // Size query: say how much is needed, touch nothing.
        return reply.len() as i32;
    }
    if out_cap < reply.len() {
        return EXT_ERR_BUFFER_TOO_SMALL;
    }
    // SAFETY: the host allocated at least `out_cap` bytes and promises it is
    // writable; `reply.len() <= out_cap` was just checked.
    unsafe { std::ptr::copy_nonoverlapping(reply.as_ptr(), out_ptr, reply.len()) };
    log("acme.wasm-hello: bindings written");
    reply.len() as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn cairn_on_unload(_handle: i32) {
    log("acme.wasm-hello: unloading");
    // The host API belongs to the `cairn_on_load` call that created this
    // instance, so by teardown there is nothing to read. The import must refuse
    // instead of dereferencing what used to be there — this call is here to
    // keep that promise honest, and a build that hands back a stale pointer
    // fails the loader's round-trip test instead of crashing a user's window on
    // the next cluster switch.
    let (status, _) = read_key("cairn.host/cluster-snapshot@1");
    if status != EXT_ERR_MISSING {
        log("acme.wasm-hello: teardown read returned something other than MISSING");
    }
}
