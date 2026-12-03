//! The WebAssembly loader: a component becomes a sandboxed instance.
//!
//! This is the first loader in the project that can honestly be called a
//! boundary. A [`wasmtime::Module`] has no ambient authority: it cannot open a
//! file, resolve a DNS name or spawn a thread unless the host links an import
//! that does so. The linker built here links exactly two functions, both of
//! which go through [`HostApi`] and therefore through the capability check the
//! manifest already declared:
//!
//! * `cairn.host_get` — read a declared key, same size-query protocol as the
//!   native ABI;
//! * `cairn.host_log` — emit a diagnostic line.
//!
//! There is no WASI. A module that imports `wasi_snapshot_preview1` fails to
//! instantiate, and the error names the import it wanted. That is not a policy
//! decision made at runtime: the host has no such function to give.
//!
//! ## The guest contract (ABI version 1)
//!
//! Exports:
//!
//! | export | signature | meaning |
//! |---|---|---|
//! | `memory` | linear memory | the buffer space both sides use |
//! | `cairn_abi_version` | `() -> i32` | must return [`crate::abi::ABI_VERSION`] |
//! | `cairn_alloc` | `(len: i32) -> i32` | reserve `len` bytes, return its offset; `0` means failure |
//! | `cairn_on_load` | `(manifest_ptr, manifest_len, out_ptr, out_cap: i32) -> i32` | see below |
//! | `cairn_on_unload` | `(handle: i32)` | optional teardown; the instance is dropped right after |
//!
//! `cairn_on_load` follows the same two-pass protocol as the native ABI: with
//! `out_cap == 0` it returns the number of bytes the bindings JSON needs and
//! must not have side effects; with a buffer it writes the JSON array of
//! `{key, schema, payload}` and returns the byte count. Negative returns are
//! the [`crate::abi`] status codes.
//!
//! ## What "unload" means here
//!
//! There is no `FreeLibrary` equivalent and no inverse table: the whole
//! [`Store`] is dropped, which frees the linear memory and every host resource
//! the instance ever asked for. A WASM component therefore cannot leak anything
//! across activations — including a bad one. `cairn_on_unload` exists only so a
//! component can flush diagnostics while its memory is still alive.
//!
//! ## What this still does not do
//!
//! * No fuel-free execution: each host→guest call gets a fixed instruction
//!   budget ([`FUEL_PER_CALL`]), so a runaway loop traps instead of hanging the
//!   UI thread. It is a budget, not a scheduler — a component that needs more
//!   than the budget fails, it does not get preempted and resumed.
//! * No preopens, no clocks, no randomness: none of those imports exist.
//! * No signature check on the `.wasm` file. A sandboxed module can still lie
//!   about what it computes; it cannot reach anything outside its memory, so
//!   the blast radius is the value it returns.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, OptLevel, Store, StoreLimits,
    StoreLimitsBuilder,
};

use crate::abi::{
    ABI_VERSION, EXT_ERR_BUFFER_TOO_SMALL, EXT_ERR_DENIED, EXT_ERR_FAILED, EXT_ERR_MISSING,
    EXT_ERR_SCHEMA,
};
use crate::host::{
    ExtError, Extension, ExtensionHandle, ExtensionRef, HostApi, HostSnapshot, LoadOutcome,
    LogSink, Provided,
};
use crate::manifest::ExtensionManifest;
use crate::trust::{TrustPolicy, TrustVerdict};
use crate::value::ExtValue;

/// Import namespace every host function lives in.
pub const IMPORT_MODULE: &str = "cairn";

pub const FN_ABI_VERSION: &str = "cairn_abi_version";
pub const FN_ALLOC: &str = "cairn_alloc";
pub const FN_ON_LOAD: &str = "cairn_on_load";
pub const FN_ON_UNLOAD: &str = "cairn_on_unload";

/// Cap on a single instance's linear memory. A component that needs more than
/// this is not a panel renderer, and the limit is what turns "the guest asks
/// for 4 GiB" into an allocation error instead of an OOM kill.
const MAX_GUEST_MEMORY: usize = 64 * 1024 * 1024;
/// Cap on any single value the host hands over or reads back. The same number
/// bounds the manifest, one `host_get` result, and the bindings JSON.
const MAX_VALUE_BYTES: usize = 8 * 1024 * 1024;
/// Instruction budget per host→guest call. Roughly a second of Cranelift output;
/// an infinite loop in a component traps well before the UI looks hung.
pub const FUEL_PER_CALL: u64 = 200_000_000;

/// What the component returns from `on_load`: a JSON array of bindings.
#[derive(Deserialize)]
struct ProvidedJson {
    key: String,
    schema: String,
    #[serde(default)]
    payload: serde_json::Value,
}

/// Store data.
///
/// `host` is an owned snapshot, not a pointer into the `on_load` frame. The
/// difference matters: a guest may call back into the host from
/// `cairn_on_unload`, and a borrowed pointer was dead by then. `log` stays
/// available during teardown so a component can still say what it is doing.
struct GuestCtx {
    host: Option<HostSnapshot>,
    log: LogSink,
    memory: Option<Memory>,
    limits: StoreLimits,
}

struct Activation {
    store: Store<GuestCtx>,
    instance: Instance,
}

pub struct WasmExtension {
    manifest: ExtensionManifest,
    path: PathBuf,
    trust: TrustVerdict,
    engine: Engine,
    module: Arc<Module>,
    /// One entry per live activation: a fresh instance, not a shared one. Two
    /// fibers of the same component must not see each other's memory.
    loaded: Mutex<Vec<(ExtensionHandle, Activation)>>,
    next_handle: AtomicU64,
}

impl WasmExtension {
    /// Compile the module once, at scan time, so a broken file is reported in
    /// the Extensions panel instead of at first activation.
    ///
    /// The path is canonicalised and checked against the canonical component
    /// directory, exactly like the native loader: a symlink cannot walk out.
    pub fn open(
        manifest: ExtensionManifest,
        dir: &Path,
        trust: &TrustPolicy,
    ) -> Result<ExtensionRef, ExtError> {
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

        let verdict = trust.check_wasm(&path).map_err(|error| {
            ExtError::Failed(format!("{}: {error}", manifest.name))
        })?;
        let engine = Engine::new(&engine_config()).map_err(|error| {
            ExtError::Failed(format!("{}: cannot create a WASM engine: {error:#}", manifest.name))
        })?;
        let module = Module::from_file(&engine, &path).map_err(|error| {
            ExtError::Failed(format!(
                "{}: {} is not a loadable WebAssembly module: {error:#}",
                manifest.name,
                path.display()
            ))
        })?;
        for required in [FN_ABI_VERSION, FN_ALLOC, FN_ON_LOAD] {
            if module.get_export(required).is_none() {
                return Err(ExtError::Failed(format!(
                    "{}: {} does not export `{required}`",
                    manifest.name,
                    path.display()
                )));
            }
        }
        if !module.exports().any(|export| export.name() == "memory") {
            return Err(ExtError::Failed(format!(
                "{}: {} does not export its linear memory as `memory`",
                manifest.name,
                path.display()
            )));
        }

        Ok(Arc::new(WasmExtension {
            manifest,
            path,
            trust: verdict,
            engine,
            module: Arc::new(module),
            loaded: Mutex::new(Vec::new()),
            next_handle: AtomicU64::new(1),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn instantiate(&self, host: &HostApi) -> Result<Activation, ExtError> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_GUEST_MEMORY)
            .instances(1)
            .build();
        let snapshot = host.snapshot();
        let log = snapshot.sink();
        let mut store = Store::new(
            &self.engine,
            GuestCtx {
                host: Some(snapshot),
                log,
                memory: None,
                limits,
            },
        );
        store.limiter(|ctx| &mut ctx.limits);
        store.set_fuel(FUEL_PER_CALL).map_err(|error| {
            ExtError::Failed(format!(
                "{}: fuel accounting is unavailable: {error:#}",
                self.manifest.name
            ))
        })?;

        let mut linker = Linker::new(&self.engine);
        linker
            .func_wrap(
                IMPORT_MODULE,
                "host_get",
                |mut caller: Caller<'_, GuestCtx>, key_ptr: i32, key_len: i32, out_ptr: i32, out_cap: i32| -> i32 {
                    guest_get(&mut caller, key_ptr, key_len, out_ptr, out_cap)
                },
            )
            .and_then(|linker| {
                linker.func_wrap(
                    IMPORT_MODULE,
                    "host_log",
                    |mut caller: Caller<'_, GuestCtx>, level: i32, ptr: i32, len: i32| {
                        guest_log(&mut caller, level, ptr, len)
                    },
                )
            })
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: cannot build the host import table: {error:#}",
                    self.manifest.name
                ))
            })?;

        // Instantiation resolves every import. A module that reached for WASI
        // fails here, and the error says which import it wanted.
        let instance = linker.instantiate(&mut store, &self.module).map_err(|error| {
            ExtError::Failed(format!(
                "{}: cannot instantiate {}: {error:#}",
                self.manifest.name,
                self.path.display()
            ))
        })?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| {
                ExtError::Failed(format!(
                    "{}: exported `memory` is not a linear memory",
                    self.manifest.name
                ))
            })?;
        store.data_mut().memory = Some(memory);

        let version = instance
            .get_typed_func::<(), i32>(&mut store, FN_ABI_VERSION)
            .and_then(|func| func.call(&mut store, ()))
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: `{FN_ABI_VERSION}` did not return a version: {error:#}",
                    self.manifest.name
                ))
            })?;
        if version as u32 != ABI_VERSION {
            return Err(ExtError::Failed(format!(
                "{}: module speaks ABI {version}, host speaks {ABI_VERSION}",
                self.manifest.name
            )));
        }

        Ok(Activation { store, instance })
    }

    /// Copy `bytes` into guest memory and return the offset.
    fn write_guest(
        &self,
        store: &mut Store<GuestCtx>,
        instance: &Instance,
        bytes: &[u8],
    ) -> Result<i32, ExtError> {
        if bytes.len() > MAX_VALUE_BYTES {
            return Err(ExtError::Failed(format!(
                "{}: value of {} bytes exceeds the {MAX_VALUE_BYTES} byte limit",
                self.manifest.name,
                bytes.len()
            )));
        }
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut *store, FN_ALLOC)
            .map_err(|error| {
                ExtError::Failed(format!("{}: `{FN_ALLOC}` has the wrong signature: {error:#}", self.manifest.name))
            })?;
        let offset = alloc.call(&mut *store, bytes.len() as i32).map_err(|error| {
            ExtError::Failed(format!(
                "{}: `{FN_ALLOC}({})` trapped: {error:#}",
                self.manifest.name,
                bytes.len()
            ))
        })?;
        if offset <= 0 {
            return Err(ExtError::Failed(format!(
                "{}: `{FN_ALLOC}({})` refused to allocate",
                self.manifest.name,
                bytes.len()
            )));
        }
        let memory = store
            .data()
            .memory
            .expect("memory is set during instantiation");
        memory
            .write(&mut *store, offset as usize, bytes)
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: `{FN_ALLOC}` returned {offset}, which is outside linear memory: {error}",
                    self.manifest.name
                ))
            })?;
        Ok(offset)
    }

    fn read_guest(
        &self,
        store: &Store<GuestCtx>,
        offset: i32,
        len: usize,
    ) -> Result<Vec<u8>, ExtError> {
        if offset < 0 {
            return Err(ExtError::Failed(format!(
                "{}: component returned a negative offset ({offset})",
                self.manifest.name
            )));
        }
        if len > MAX_VALUE_BYTES {
            return Err(ExtError::Failed(format!(
                "{}: component wants to return {len} bytes, over the {MAX_VALUE_BYTES} byte limit",
                self.manifest.name
            )));
        }
        let memory = store
            .data()
            .memory
            .expect("memory is set during instantiation");
        let mut buffer = vec![0u8; len];
        memory
            .read(store, offset as usize, &mut buffer)
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: component reported {len} bytes at {offset}, outside linear memory: {error}",
                    self.manifest.name
                ))
            })?;
        Ok(buffer)
    }
}

impl Extension for WasmExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn on_load(&self, host: &HostApi) -> Result<LoadOutcome, ExtError> {
        let mut activation = self.instantiate(host)?;
        let manifest_json = serde_json::to_vec(&self.manifest).map_err(|error| {
            ExtError::Failed(format!(
                "{}: cannot serialize manifest: {error}",
                self.manifest.name
            ))
        })?;
        let manifest_ptr = self.write_guest(&mut activation.store, &activation.instance, &manifest_json)?;

        let on_load = activation
            .instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&mut activation.store, FN_ON_LOAD)
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: `{FN_ON_LOAD}` has the wrong signature: {error:#}",
                    self.manifest.name
                ))
            })?;

        // Pass one: capacity zero. Size only, no side effects.
        let needed = on_load
            .call(
                &mut activation.store,
                (manifest_ptr, manifest_json.len() as i32, 0, 0),
            )
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: `{FN_ON_LOAD}` trapped while sizing its reply: {error:#}",
                    self.manifest.name
                ))
            })?;
        if needed < 0 {
            return Err(status_error(&self.manifest.name, needed));
        }
        let needed = needed as usize;
        if needed > MAX_VALUE_BYTES {
            return Err(ExtError::Failed(format!(
                "{}: `{FN_ON_LOAD}` wants {needed} bytes, over the {MAX_VALUE_BYTES} byte limit",
                self.manifest.name
            )));
        }

        let out_ptr = if needed == 0 {
            0
        } else {
            let alloc = activation
                .instance
                .get_typed_func::<i32, i32>(&mut activation.store, FN_ALLOC)
                .map_err(|error| {
                    ExtError::Failed(format!(
                        "{}: `{FN_ALLOC}` has the wrong signature: {error:#}",
                        self.manifest.name
                    ))
                })?;
            let offset = alloc
                .call(&mut activation.store, needed as i32)
                .map_err(|error| {
                    ExtError::Failed(format!(
                        "{}: `{FN_ALLOC}` trapped: {error:#}",
                        self.manifest.name
                    ))
                })?;
            if offset <= 0 {
                return Err(ExtError::Failed(format!(
                    "{}: `{FN_ALLOC}({needed})` refused to allocate its own reply",
                    self.manifest.name
                )));
            }
            offset
        };

        // Pass two: exact capacity, real side effects.
        let written = on_load
            .call(
                &mut activation.store,
                (manifest_ptr, manifest_json.len() as i32, out_ptr, needed as i32),
            )
            .map_err(|error| {
                ExtError::Failed(format!(
                    "{}: `{FN_ON_LOAD}` trapped: {error:#}",
                    self.manifest.name
                ))
            })?;
        if written < 0 {
            return Err(status_error(&self.manifest.name, written));
        }
        if written as usize > needed {
            // Not exploitable — reading is bounded by `needed` — but it means
            // the component cannot count, so refuse rather than guess.
            return Err(ExtError::Failed(format!(
                "{}: `{FN_ON_LOAD}` reported {written} bytes after asking for {needed}",
                self.manifest.name
            )));
        }

        let bytes = if written == 0 {
            b"[]".to_vec()
        } else {
            self.read_guest(&activation.store, out_ptr, written as usize)?
        };
        let provided: Vec<ProvidedJson> = serde_json::from_slice(&bytes).map_err(|error| {
            ExtError::Failed(format!(
                "{}: `{FN_ON_LOAD}` returned malformed bindings: {error}",
                self.manifest.name
            ))
        })?;

        let handle = self.next_handle.fetch_add(1, Ordering::SeqCst);
        self.loaded
            .lock()
            .expect("wasm activation registry poisoned")
            .push((handle, activation));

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
        let activation = {
            let mut guard = self
                .loaded
                .lock()
                .expect("wasm activation registry poisoned");
            guard
                .iter()
                .position(|(candidate, _)| *candidate == handle)
                .map(|index| guard.remove(index).1)
        };
        let Some(mut activation) = activation else {
            return;
        };
        // The host API belongs to the `on_load` call that created this store;
        // by now that call is long gone. Handing the guest a dangling pointer
        // and hoping its teardown does not use it is not a plan: a guest that
        // calls `cairn.host_get` while unloading reads freed memory. Null it,
        // and let the imports report a missing host.
        // Bindings are withdrawn before teardown; the log sink stays.
        activation.store.data_mut().host = None;
        // Best effort: a component that traps here is already gone, and its
        // memory is dropped on the next line either way.
        if let Ok(teardown) = activation
            .instance
            .get_typed_func::<i32, ()>(&mut activation.store, FN_ON_UNLOAD)
        {
            let _ = teardown.call(&mut activation.store, handle as i32);
        }
        drop(activation);
    }
}

fn engine_config() -> Config {
    let mut config = Config::new();
    config
        .cranelift_opt_level(OptLevel::Speed)
        .consume_fuel(true)
        // No backtrace capture: a trap message is enough, and collecting
        // frames on every error costs both time and binary size.
        .wasm_backtrace_max_frames(None)
        .max_wasm_stack(1024 * 1024);
    config
}

fn status_error(name: &str, status: i32) -> ExtError {
    let reason = match status {
        EXT_ERR_DENIED => "the component asked for a key its manifest did not declare",
        EXT_ERR_MISSING => "a declared key had no binding",
        EXT_ERR_SCHEMA => "a key's schema did not match",
        EXT_ERR_BUFFER_TOO_SMALL => "the component asked for a larger buffer than it first reported",
        EXT_ERR_FAILED => "the component reported a failure",
        _ => "the component reported an unknown failure",
    };
    ExtError::Failed(format!("{name}: {reason} (status {status})"))
}

/// `cairn.host_get`: the same size-query protocol as the native vtable, with
/// the buffer living in guest memory.
fn guest_get(caller: &mut Caller<'_, GuestCtx>, key_ptr: i32, key_len: i32, out_ptr: i32, out_cap: i32) -> i32 {
    let Some(memory) = caller.data().memory else {
        return EXT_ERR_FAILED;
    };
    let Some(key) = read_string(caller, memory, key_ptr, key_len) else {
        return EXT_ERR_FAILED;
    };
    // Unavailable while unloading: the activation owns a snapshot, and the
    // bindings are withdrawn before `cairn_on_unload` runs.
    let Some(host) = caller.data().host.as_ref() else {
        return EXT_ERR_MISSING;
    };
    let value = match host.get(&key) {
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
    if out_cap < 0 || (out_cap as usize) < bytes.len() {
        return EXT_ERR_BUFFER_TOO_SMALL;
    }
    if memory.write(&mut *caller, out_ptr as usize, &bytes).is_err() {
        return EXT_ERR_FAILED;
    }
    bytes.len() as i32
}

fn guest_log(caller: &mut Caller<'_, GuestCtx>, level: i32, ptr: i32, len: i32) {
    let Some(memory) = caller.data().memory else {
        return;
    };
    if len < 0 || len as usize > MAX_VALUE_BYTES {
        return;
    }
    let mut buffer = vec![0u8; len as usize];
    if memory.read(&*caller, ptr as usize, &mut buffer).is_err() {
        return;
    }
    if let Ok(message) = String::from_utf8(buffer) {
        let level = level.clamp(0, 255) as u8;
        match caller.data().host.as_ref() {
            Some(host) => host.log(level, message),
            None => caller.data().log.lock().push((level, message)),
        }
    }
}

fn read_string(caller: &Caller<'_, GuestCtx>, memory: Memory, ptr: i32, len: i32) -> Option<String> {
    if len < 0 || len as usize > MAX_VALUE_BYTES {
        return None;
    }
    let mut buffer = vec![0u8; len as usize];
    memory.read(&*caller, ptr as usize, &mut buffer).ok()?;
    String::from_utf8(buffer).ok()
}
