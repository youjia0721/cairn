//! The native loader, exercised through a real `.dll`.
//!
//! `crates/cairn-ext-sample` compiles to a shared library that knows nothing
//! about the host at compile time. These tests open it, compose it through the
//! ordinary bridge, withdraw it, and check that the process really got its
//! modules back — the P2 claim written as an executable statement.
//!
//! Cargo does not build a `cdylib` just to run a test, so the first test that
//! needs the artifact builds it into `target/native-loader-build` (a separate
//! target directory, because a nested cargo sharing the outer one would wait on
//! a lock the outer cargo holds). Later runs reuse it.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use cairn_core::loader::{Entry, Loader};
use cairn_core::{Component, Context, Runtime, State};
use cairn_ext::keys::{HOST_SNAPSHOT_KEY, HOST_SNAPSHOT_SCHEMA, intern_key};
use cairn_ext::registry::ExtensionSet;
use cairn_ext::value::HostBinding;
use serde_json::json;

const GREETING: &str = "acme.native/greeting@1";
const DLL_NAME: &str = "cairn_ext_sample.dll";

static UNIQUE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

/// Is a module with this base name currently mapped into the test process?
fn module_mapped(name: &str) -> bool {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    !unsafe { GetModuleHandleW(wide.as_ptr()) }.is_null()
}

fn sample_dll() -> PathBuf {
    // The test executable can live in `target/<profile>/deps` or in a
    // cargo-generated build directory, so walk up until the artifact appears
    // instead of assuming a fixed depth.
    let mut dir = std::env::current_exe().expect("test executable path");
    while dir.pop() {
        let candidate = dir.join(DLL_NAME);
        if candidate.is_file() {
            return candidate;
        }
    }
    build_sample()
}

/// `cargo test` builds this package's test target but not its `cdylib`, so on a
/// clean tree the artifact may not exist yet. Build it once into a separate
/// target directory: a nested cargo sharing the outer one would wait on a lock
/// the outer cargo holds until the tests finish.
fn build_sample() -> PathBuf {
    let package = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = package
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let target = workspace.join("target").join("native-loader-build");
    let release = !cfg!(debug_assertions);

    let mut command = Command::new(env!("CARGO"));
    command
        .current_dir(workspace)
        .env("CARGO_TARGET_DIR", &target)
        .args(["build", "-p", "cairn-ext-sample"]);
    if release {
        command.arg("--release");
    }
    let status = command.status().expect("spawn cargo build");
    assert!(status.success(), "`cargo build -p cairn-ext-sample` failed");

    let profile = if release { "release" } else { "debug" };
    let dll = target.join(profile).join(DLL_NAME);
    assert!(dll.is_file(), "{} was not produced", dll.display());
    dll
}

/// A throwaway component directory with its own copy of the module.
///
/// The copy gets a unique base name because Windows identifies modules by base
/// name: two tests loading `cairn_ext_sample.dll` would share one instance and
/// one set of statics.
struct Fixture {
    root: PathBuf,
    component: PathBuf,
    dll_name: String,
}

impl Fixture {
    /// `build_manifest` receives the unique module file name, so the manifest
    /// and the copied file can never disagree.
    ///
    /// The sample DLL is not Authenticode-signed — it is built on the spot —
    /// so the fixture has to opt in explicitly, which is exactly what a user
    /// would do for an unsigned component.
    fn new(build_manifest: impl FnOnce(&str) -> String) -> Fixture {
        Fixture::new_with_policy(build_manifest, Some(r#"{"allow_unsigned": true}"#))
    }

    fn new_with_policy(
        build_manifest: impl FnOnce(&str) -> String,
        trust_json: Option<&str>,
    ) -> Fixture {
        let index = UNIQUE.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "cairn-native-test-{}-{index}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let component = root.join("acme.native");
        fs::create_dir_all(&component).expect("create component dir");
        let dll_name = format!("cairn_ext_sample_{}_{index}.dll", std::process::id());
        fs::copy(sample_dll(), component.join(&dll_name)).expect("copy module");
        fs::write(component.join("manifest.json"), build_manifest(&dll_name))
            .expect("write manifest");
        if let Some(policy) = trust_json {
            fs::write(root.join("trust.json"), policy).expect("write trust policy");
        }
        Fixture {
            root,
            component,
            dll_name,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn manifest(dll: &str, with_inject: bool) -> String {
    let injects = if with_inject {
        r#""injects": [{"key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1"}],"#
    } else {
        ""
    };
    format!(
        r#"{{
            "name": "acme.native",
            "version": "1.0.0",
            "module": "{dll}",
            "provides": [{{"key": "acme.native/greeting@1", "schema": "acme.native/greeting.v1"}}],
            {injects}
            "capabilities": ["cluster.read"]
        }}"#
    )
}

fn host_entry() -> Entry {
    let key = intern_key(HOST_SNAPSHOT_KEY);
    let component = Component::builder("test:host-snapshot")
        .apply(move |ctx, _| {
            let _ = ctx.set(
                key,
                HostBinding::new(key, HOST_SNAPSHOT_SCHEMA, json!({ "objects": 42 }), "test.host"),
            );
            Ok(())
        })
        .build();
    Entry::new("host", component, ())
}

#[test]
fn a_dll_composes_through_the_same_bridge_as_an_in_process_component() {
    let fixture = Fixture::new(|dll| manifest(dll, true));
    let set = ExtensionSet::from_dir(&fixture.root, &HashMap::new());
    assert_eq!(set.len(), 1, "scan report: {:?}", set.report);

    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let mut loader = Loader::new(ctx.clone());
    let mut entries = vec![host_entry()];
    entries.extend(set.entries());

    let report = loader.render(&entries);
    assert_eq!(report.created, 2, "{report:?}");
    runtime.refresh_all();
    assert!(module_mapped(&fixture.dll_name), "the loader mapped the module");

    let binding = ctx
        .get::<HostBinding>(intern_key(GREETING))
        .expect("the component installed its binding");
    assert_eq!(
        binding.value().payload.get("objects").and_then(|v| v.as_u64()),
        Some(42),
        "the DLL read the host's coeffect through the vtable"
    );
    assert!(matches!(
        loader.fiber("ext/acme.native").unwrap().state(),
        State::Active
    ));

    // Withdraw it: the binding goes away and so does the mapped module.
    loader.render(&[host_entry()]);
    runtime.refresh_all();
    assert!(
        ctx.get::<HostBinding>(intern_key(GREETING)).is_none(),
        "binding withdrawn with the fiber"
    );
    assert!(
        !module_mapped(&fixture.dll_name),
        "FreeLibrary ran, so the process is back to its previous module set"
    );
}

#[test]
fn disabling_and_reenabling_reloads_the_module_without_a_restart() {
    let fixture = Fixture::new(|dll| manifest(dll, true));
    let set = ExtensionSet::from_dir(&fixture.root, &HashMap::new());
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let mut loader = Loader::new(ctx.clone());
    let entries = {
        let mut entries = vec![host_entry()];
        entries.extend(set.entries());
        entries
    };

    loader.render(&entries);
    runtime.refresh_all();
    assert!(module_mapped(&fixture.dll_name));

    let spec = set.specs.first().expect("one spec");
    let mut disabled = vec![host_entry(), spec.entry().disabled(true)];
    loader.render(&disabled);
    runtime.refresh_all();
    assert!(!module_mapped(&fixture.dll_name));
    assert!(ctx.get::<HostBinding>(intern_key(GREETING)).is_none());

    disabled[1] = spec.entry();
    let report = loader.render(&disabled);
    runtime.refresh_all();
    assert_eq!(report.created, 1, "a fresh fiber, not a revived one: {report:?}");
    assert!(module_mapped(&fixture.dll_name));
    assert!(ctx.get::<HostBinding>(intern_key(GREETING)).is_some());
}

#[test]
fn the_abi_capability_check_still_applies_to_native_code() {
    // Same module, but the manifest does not declare the snapshot coeffect.
    // The component asks for it through `get`; the host must refuse, the load
    // must fail, and nothing may be left behind.
    let fixture = Fixture::new(|dll| manifest(dll, false));
    let set = ExtensionSet::from_dir(&fixture.root, &HashMap::new());
    assert_eq!(set.len(), 1, "{:?}", set.report);
    // The bridge never runs `on_load` without resolving declared injects, so
    // the component is opened directly to reach the vtable path.
    let ext = cairn_ext::NativeExtension::open(
        set.specs[0].manifest.clone(),
        &fixture.component,
        &cairn_ext::TrustPolicy::allow_all(),
    )
    .expect("open the module");
    let host = carve_out::empty_host();
    let error = ext.on_load(&host).expect_err("undeclared read must fail");
    assert!(
        error.to_string().contains("denied") || error.to_string().contains("status -2"),
        "unexpected error: {error}"
    );
    assert!(!module_mapped(&fixture.dll_name), "the failed load unloaded the module");
}

#[test]
fn a_missing_module_is_reported_not_ignored() {
    let fixture = Fixture::new(|_| manifest("absent.dll", true));
    let set = ExtensionSet::from_dir(&fixture.root, &HashMap::new());
    assert_eq!(set.len(), 0);
    assert_eq!(set.report.errors.len(), 1, "{:?}", set.report);
    assert!(
        set.report.errors[0].contains("absent.dll"),
        "the error names the file: {:?}",
        set.report.errors
    );
}

/// Small helper so the capability test can build a host with no bindings.
mod carve_out {
    use std::collections::BTreeMap;

    use cairn_ext::host::HostApi;

    pub fn empty_host() -> HostApi {
        HostApi::new(BTreeMap::new(), BTreeMap::new())
    }
}

#[test]
fn an_unsigned_module_is_refused_until_the_directory_allows_it() {
    // No trust.json: the default policy is strict. A .dll is arbitrary code
    // with the user's rights, so the host refuses it before LoadLibraryExW and
    // says what to write if the user really means it.
    let fixture = Fixture::new_with_policy(|dll| manifest(dll, true), None);
    let set = ExtensionSet::from_dir(&fixture.root, &HashMap::new());
    assert_eq!(set.len(), 0, "an unsigned module must not load");
    let errors = set.report.errors.join("\n");
    assert!(
        errors.contains("unsigned"),
        "the error says why: {errors}"
    );
    assert!(
        errors.contains("trust.json"),
        "the error says what to do: {errors}"
    );
    assert!(
        !module_mapped(&fixture.dll_name),
        "a refused module is never mapped into the process"
    );
}
