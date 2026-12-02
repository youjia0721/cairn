//! The native (P2) loader: a component becomes a real shared library.
//!
//! Nothing about the contract changes here. [`crate::host::Extension`] is still
//! the only thing the bridge knows; this file supplies an implementation whose
//! `on_load` / `on_unload` are calls into a `cdylib` exporting
//! [`crate::abi::ENTRY_SYMBOL`]. The manifest, the keys, the schema check and
//! the byte protocol are byte-for-byte the same ones the in-process sample
//! components use — that is the claim the ABI was written for, and these tests
//! are the first time it is actually exercised.
//!
//! ## What this is *not*
//!
//! In-process code cannot be sandboxed. Loading a `.dll` here grants it the
//! host's full authority: it can read files, open sockets, and call anything
//! the process can call. The ABI's capability mediation (`get` refuses
//! undeclared keys) constrains what the *host* hands over; it does not
//! constrain what arbitrary machine code does on its own. Real containment needs
//! a process boundary or a WASM runtime, neither of which exists yet — see
//! `docs/EXTENSIONS.md`. Do not describe this loader as a sandbox.
//!
//! ## Lifetime rules the component must follow
//!
//! * The `HostVtableV1` pointer and its `host_ctx` are valid **only for the
//!   duration of the `on_load` call**. Copy what you need; do not store them.
//! * `manifest_ptr` is borrowed for the same duration, and is not NUL
//!   terminated.
//! * Every inverse registered through `track` runs before `on_unload` is
//!   called, in reverse order, exactly once. Code the inverse points at must
//!   therefore live in the module until `on_unload` returns — the host unloads
//!   the library only after that.
//! * A panic must not unwind out of an exported function. Catch it inside the
//!   module; across the C boundary unwinding is undefined behaviour (and the
//!   standard library aborts).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;

use crate::abi::{
    ABI_VERSION, EXT_ERR_ABI, EXT_ERR_BUFFER_TOO_SMALL, EXT_ERR_DENIED, EXT_ERR_FAILED,
    EXT_ERR_MISSING, EXT_ERR_SCHEMA, ExtensionExportsV1, HostVtableV1,
};
use crate::host::{
    ExtError, Extension, ExtensionHandle, ExtensionRef, HostApi, LoadOutcome, Provided,
};
use crate::manifest::{ExtensionManifest, ModuleKind};
use crate::trust::{TrustPolicy, TrustVerdict};
use crate::value::ExtValue;

/// A `*const ExtensionExportsV1` that may cross threads. The pointee is static
/// data inside the loaded module, and the module stays loaded while any
/// `Loaded` value exists; the unsafety is the raw pointer, not the sharing.
#[derive(Clone, Copy)]
struct ExportsPtr(*const ExtensionExportsV1);
unsafe impl Send for ExportsPtr {}
unsafe impl Sync for ExportsPtr {}

struct Loaded {
    module: NativeModule,
    exports: ExportsPtr,
    inverses: Vec<(u64, extern "C" fn(u64))>,
}

/// What a component returns from `on_load`: a JSON array of provided bindings.
#[derive(Deserialize)]
struct ProvidedJson {
    key: String,
    schema: String,
    #[serde(default)]
    payload: serde_json::Value,
}

pub struct NativeExtension {
    manifest: ExtensionManifest,
    path: PathBuf,
    trust: TrustVerdict,
    /// One entry per live activation. Re-enabling a component creates a new
    /// fiber with a new handle, so this is a list, not a slot.
    loaded: Mutex<Vec<(ExtensionHandle, Loaded)>>,
}

impl NativeExtension {
    /// Resolve `manifest.module` against the component's own directory.
    ///
    /// The path is canonicalised *and* checked against the canonical directory,
    /// so a symlink inside the directory cannot be used to step outside it.
    pub fn open(
        manifest: ExtensionManifest,
        dir: &Path,
        trust: &TrustPolicy,
    ) -> Result<ExtensionRef, ExtError> {
        if manifest.module_kind() == ModuleKind::Wasm {
            return Err(ExtError::Failed(format!(
                "{}: WASM modules are not loadable yet; this build only opens native libraries",
                manifest.name
            )));
        }
        let dir = std::fs::canonicalize(dir).map_err(|error| {
            ExtError::Failed(format!(
                "{}: cannot resolve component directory {}: {error}",
                manifest.name,
                dir.display()
            ))
        })?;
        let declared = dir.join(&manifest.module);
        let path = std::fs::canonicalize(&declared).map_err(|error| {
            ExtError::Failed(format!(
                "{}: module {} is missing or unreadable: {error}",
                manifest.name,
                declared.display()
            ))
        })?;
        if !path.starts_with(&dir) {
            return Err(ExtError::Failed(format!(
                "{}: module {} resolves outside the component directory",
                manifest.name,
                path.display()
            )));
        }
        // Before LoadLibraryExW, because that call *is* the moment the code
        // gains the host's authority. A signature check after the load would be
        // a report, not a gate.
        let verdict = trust.check_native(&path).map_err(|error| {
            ExtError::Failed(format!("{}: {error}", manifest.name))
        })?;
        Ok(Arc::new(NativeExtension {
            manifest,
            path,
            trust: verdict,
            loaded: Mutex::new(Vec::new()),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Extension for NativeExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn on_load(&self, host: &HostApi) -> Result<LoadOutcome, ExtError> {
        let module = NativeModule::open(&self.path)?;
        let exports = ExportsPtr(module.entry_point(&self.path)?);
        let api = AbiHost::new(host);
        let vtable = api.vtable();

        let manifest_json = serde_json::to_vec(&self.manifest).map_err(|error| {
            ExtError::Failed(format!("{}: cannot serialize manifest: {error}", self.manifest.name))
        })?;

        let mut handle: ExtensionHandle = 0;
        // Pass one: capacity zero. A component must answer with the number of
        // bytes it needs and must not perform side effects yet (see abi.rs).
        let needed = unsafe {
            ((*exports.0).on_load)(
                &vtable,
                manifest_json.as_ptr(),
                manifest_json.len(),
                &mut handle,
                std::ptr::null_mut(),
                0,
            )
        };
        if needed < 0 {
            return Err(load_error(&self.manifest.name, needed));
        }

        let mut buffer = vec![0u8; needed as usize];
        let written = unsafe {
            ((*exports.0).on_load)(
                &vtable,
                manifest_json.as_ptr(),
                manifest_json.len(),
                &mut handle,
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        if written < 0 {
            // The component may have registered inverses or created resources
            // before failing; the host is responsible for undoing them, because
            // the component has no other way to learn that its load was
            // abandoned.
            abandon(&api, exports, handle);
            return Err(load_error(&self.manifest.name, written));
        }
        buffer.truncate(written as usize);

        let provided: Vec<ProvidedJson> = match serde_json::from_slice(&buffer) {
            Ok(provided) => provided,
            Err(error) => {
                abandon(&api, exports, handle);
                return Err(ExtError::Failed(format!(
                    "{}: on_load returned malformed bindings: {error}",
                    self.manifest.name
                )));
            }
        };

        let inverses = api.into_inverses();
        self.loaded
            .lock()
            .expect("native extension registry poisoned")
            .push((
                handle,
                Loaded {
                    module,
                    exports,
                    inverses,
                },
            ));

        Ok(LoadOutcome {
            handle,
            provided: provided
                .into_iter()
                .map(|item| Provided {
                    key: item.key,
                    value: ExtValue::new(item.schema, item.payload),
                })
                .collect(),
        })
    }

    fn trust(&self) -> Option<&TrustVerdict> {
        Some(&self.trust)
    }

    fn on_unload(&self, handle: ExtensionHandle) {
        let loaded = {
            let mut guard = self.loaded.lock().expect("native extension registry poisoned");
            guard
                .iter()
                .position(|(candidate, _)| *candidate == handle)
                .map(|index| guard.remove(index).1)
        };
        let Some(loaded) = loaded else {
            // The bridge may call this after a failed load that never got this
            // far; that is not an error, but it is worth a diagnostic.
            return;
        };
        let Loaded {
            module,
            exports,
            inverses,
        } = loaded;

        // Inverses first: they may point at code inside the module, and the
        // module is still loaded. This is the same LIFO order the core uses for
        // its own effects (paper §3.1).
        run_inverses(inverses);

        // Then the component's own teardown, still with the module resident.
        unsafe { ((*exports.0).on_unload)(handle) };

        // Only now is it safe to drop the library.
        drop(module);
    }
}

fn run_inverses(inverses: Vec<(u64, extern "C" fn(u64))>) {
    for (token, inverse) in inverses.into_iter().rev() {
        inverse(token);
    }
}

/// Undo a load that failed after the component had already started working.
/// The module is still resident here, so both the inverses and `on_unload` can
/// safely run.
fn abandon(api: &AbiHost<'_>, exports: ExportsPtr, handle: ExtensionHandle) {
    // `AbiHost` owns the inverse list; take it without consuming the host so
    // the caller can still drop it normally.
    let inverses = std::mem::take(
        &mut *api
            .inverses
            .lock()
            .expect("inverse registry poisoned"),
    );
    run_inverses(inverses);
    if handle != 0 {
        unsafe { ((*exports.0).on_unload)(handle) };
    }
}

fn load_error(name: &str, status: i32) -> ExtError {
    let reason = match status {
        EXT_ERR_ABI => "the component rejected the host ABI version",
        EXT_ERR_DENIED => "the component asked for an undeclared capability",
        EXT_ERR_MISSING => "a declared key had no binding",
        EXT_ERR_SCHEMA => "a key's schema did not match",
        EXT_ERR_BUFFER_TOO_SMALL => "the component asked for a larger buffer than it first reported",
        _ => "the component reported a failure",
    };
    ExtError::Failed(format!("{name}: {reason} (status {status})"))
}

/// The host side of the ABI, alive for exactly one `on_load` call.
struct AbiHost<'a> {
    api: &'a HostApi,
    inverses: Mutex<Vec<(u64, extern "C" fn(u64))>>,
}

impl<'a> AbiHost<'a> {
    fn new(api: &'a HostApi) -> AbiHost<'a> {
        AbiHost {
            api,
            inverses: Mutex::new(Vec::new()),
        }
    }

    fn vtable(&self) -> HostVtableV1 {
        HostVtableV1 {
            abi_version: ABI_VERSION,
            host_ctx: self as *const AbiHost as *const c_void,
            get: abi_get,
            log: abi_log,
            track: abi_track,
        }
    }

    fn into_inverses(self) -> Vec<(u64, extern "C" fn(u64))> {
        self.inverses
            .into_inner()
            .expect("inverse registry poisoned")
    }
}

extern "C" fn abi_get(
    ctx: *const c_void,
    key_ptr: *const u8,
    key_len: usize,
    out_ptr: *mut u8,
    out_cap: usize,
) -> i32 {
    let host = unsafe { &*(ctx as *const AbiHost) };
    let Some(key) = slice_str(key_ptr, key_len) else {
        return EXT_ERR_FAILED;
    };
    let value = match host.api.get(key) {
        Ok(value) => value,
        Err(ExtError::Denied(_)) => return EXT_ERR_DENIED,
        Err(ExtError::Missing(_)) => return EXT_ERR_MISSING,
        Err(ExtError::SchemaMismatch { .. }) => return EXT_ERR_SCHEMA,
        Err(_) => return EXT_ERR_FAILED,
    };
    let bytes = match serde_json::to_vec(&value.payload) {
        Ok(bytes) => bytes,
        Err(_) => return EXT_ERR_FAILED,
    };
    if out_cap == 0 {
        return bytes.len() as i32;
    }
    if out_cap < bytes.len() {
        return EXT_ERR_BUFFER_TOO_SMALL;
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, bytes.len()) };
    bytes.len() as i32
}

extern "C" fn abi_log(ctx: *const c_void, level: i32, ptr: *const u8, len: usize) {
    let host = unsafe { &*(ctx as *const AbiHost) };
    if let Some(message) = slice_str(ptr, len) {
        host.api.log(level.clamp(0, 255) as u8, message);
    }
}

extern "C" fn abi_track(
    ctx: *const c_void,
    inverse: extern "C" fn(u64),
    token: u64,
) -> u64 {
    let host = unsafe { &*(ctx as *const AbiHost) };
    let mut guard = host.inverses.lock().expect("inverse registry poisoned");
    guard.push((token, inverse));
    guard.len() as u64
}

fn slice_str<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if len == 0 {
        return Some("");
    }
    if ptr.is_null() {
        return None;
    }
    std::str::from_utf8(unsafe { std::slice::from_raw_parts(ptr, len) }).ok()
}

// ---------------------------------------------------------------------------
// Platform: Windows
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use crate::abi::{ENTRY_SYMBOL, EntryPointV1, ExtensionExportsV1};
    use crate::host::ExtError;

    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
    const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;

    unsafe extern "system" {
        fn LoadLibraryExW(file: *const u16, existing: *mut c_void, flags: u32) -> *mut c_void;
        fn LoadLibraryW(file: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    pub struct NativeModule {
        handle: *mut c_void,
    }

    // A module handle is process-wide state; the library itself is not tied to
    // a thread. Sharing the handle is safe as long as the library is unloaded
    // only after every activation has been torn down, which `Loaded` enforces.
    unsafe impl Send for NativeModule {}
    unsafe impl Sync for NativeModule {}

    impl NativeModule {
        pub fn open(path: &Path) -> Result<NativeModule, ExtError> {
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            // Search flags keep the loader from resolving this module's own
            // imports against the current directory or %PATH%, which is the
            // classic DLL-hijacking vector on Windows.
            let mut handle = unsafe {
                LoadLibraryExW(
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )
            };
            if handle.is_null() {
                // Older systems reject the search flags outright. Falling back
                // is still better than refusing to start, and the path is
                // absolute, so the default order finds this file first.
                handle = unsafe { LoadLibraryW(wide.as_ptr()) };
            }
            if handle.is_null() {
                return Err(ExtError::Failed(format!(
                    "cannot load {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                )));
            }
            Ok(NativeModule { handle })
        }

        pub fn entry_point(&self, path: &Path) -> Result<*const ExtensionExportsV1, ExtError> {
            let symbol = format!("{ENTRY_SYMBOL}\0");
            let proc = unsafe { GetProcAddress(self.handle, symbol.as_ptr()) };
            if proc.is_null() {
                return Err(ExtError::Failed(format!(
                    "{} does not export `{ENTRY_SYMBOL}`",
                    path.display()
                )));
            }
            // The symbol is documented to have exactly this signature; a module
            // that exports something else is simply a broken module.
            let entry: EntryPointV1 = unsafe { std::mem::transmute::<*mut c_void, EntryPointV1>(proc) };
            let exports = unsafe { entry() };
            if exports.is_null() {
                return Err(ExtError::Failed(format!(
                    "{} returned a null export table",
                    path.display()
                )));
            }
            let version = unsafe { (*exports).abi_version };
            if version != crate::abi::ABI_VERSION {
                return Err(ExtError::Failed(format!(
                    "{} speaks ABI {version}, host speaks {}",
                    path.display(),
                    crate::abi::ABI_VERSION
                )));
            }
            Ok(exports)
        }
    }

    impl Drop for NativeModule {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { FreeLibrary(self.handle) };
            }
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::Path;

    use crate::abi::ExtensionExportsV1;
    use crate::host::ExtError;

    pub struct NativeModule;

    impl NativeModule {
        pub fn open(_path: &Path) -> Result<NativeModule, ExtError> {
            Err(ExtError::Failed(
                "native modules are only loadable on Windows in this build".into(),
            ))
        }

        pub fn entry_point(&self, _path: &Path) -> Result<*const ExtensionExportsV1, ExtError> {
            Err(ExtError::Failed("unsupported platform".into()))
        }
    }
}

use platform::NativeModule;
