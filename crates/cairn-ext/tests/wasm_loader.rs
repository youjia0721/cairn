//! The WASM loader, exercised against real modules.
//!
//! The fixtures are two kinds. The first is the Rust example component in
//! `examples/wasm-component`, built for `wasm32-unknown-unknown` on demand —
//! that is the only way to know the documented ABI is actually implementable
//! from a normal crate. The rest are written as WebAssembly text so a test can
//! express a *misbehaving* module (loops forever, imports WASI, exports no
//! memory) in a few lines instead of checking in opaque bytes.
//!
//! If the `wasm32-unknown-unknown` target is not installed, the example test
//! reports that and skips; the text-module tests always run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use cairn_ext::host::{Extension, HostApi};
use cairn_ext::manifest::ExtensionManifest;
use cairn_ext::value::ExtValue;
use cairn_ext::wasm::WasmExtension;
use cairn_ext::{TrustKind, TrustPolicy};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn tmp(name: &str) -> PathBuf {
    // Tests run in parallel and two of them may use the same component name, so
    // each fixture gets its own directory rather than clearing a shared one.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let index = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{index}"));
    std::fs::create_dir_all(&dir).expect("create fixture");
    dir
}

/// Write `wasm`, a manifest naming it and a permissive `trust.json`.
fn component(name: &str, wasm: &[u8], extra: &str) -> PathBuf {
    component_with_trust(name, wasm, extra, Some(r#"{"allow_unsigned": true}"#))
}

fn component_with_trust(name: &str, wasm: &[u8], extra: &str, trust: Option<&str>) -> PathBuf {
    let dir = tmp(name);
    std::fs::write(dir.join("component.wasm"), wasm).expect("write module");
    let manifest = format!(
        r#"{{
            "name": "{name}",
            "version": "1.0.0",
            "module": "component.wasm",
            "provides": [{{"key": "{name}/greeting@1", "schema": "{name}/greeting.v1"}}]{extra}
        }}"#,
        name = name,
        extra = if extra.is_empty() {
            String::new()
        } else {
            format!(",\n{extra}")
        }
    );
    std::fs::write(dir.join("manifest.json"), manifest).expect("write manifest");
    if let Some(policy) = trust {
        std::fs::write(dir.join("trust.json"), policy).expect("write trust policy");
    }
    dir
}

fn text_module(name: &str, wat_text: &str, extra: &str) -> PathBuf {
    let wasm = wat::parse_str(wat_text).expect("the fixture itself must be valid wasm");
    component(name, &wasm, extra)
}

/// `Result<Arc<dyn Extension>, _>::expect_err` needs `Debug` on the success
/// type, and a trait object is not `Debug`. This keeps the assertions readable.
fn expect_failure<T>(result: Result<T, cairn_ext::ExtError>, what: &str) -> cairn_ext::ExtError {
    match result {
        Ok(_) => panic!("{what}"),
        Err(error) => error,
    }
}

fn open(dir: &Path) -> Result<std::sync::Arc<dyn Extension>, cairn_ext::ExtError> {
    let text = std::fs::read_to_string(dir.join("manifest.json")).expect("read manifest");
    let manifest = ExtensionManifest::parse(&text).expect("valid manifest");
    let policy = TrustPolicy::load(dir).expect("valid trust policy");
    WasmExtension::open(manifest, dir, &policy)
}

fn host(inject: &[(&str, &str)]) -> HostApi {
    let mut declared = BTreeMap::new();
    let mut resolved = BTreeMap::new();
    for (key, payload) in inject {
        let (name, major) = key.split_once('@').expect("key has a major");
        let schema = format!("{name}.v{major}");
        declared.insert(
            key.to_string(),
            cairn_ext::KeySpec {
                key: key.to_string(),
                schema: schema.clone(),
            },
        );
        resolved.insert(
            key.to_string(),
            ExtValue::new(schema, serde_json::json!(payload)),
        );
    }
    HostApi::new(declared, resolved)
}

const SNAPSHOT_KEY: &str = "cairn.host/cluster-snapshot@1";

fn with_snapshot() -> HostApi {
    host(&[(SNAPSHOT_KEY, "{\"objects\":3}")])
}

// ---------------------------------------------------------------------------
// The example component
// ---------------------------------------------------------------------------

/// Build `examples/wasm-component` for wasm32 and return the artifact, or
/// `None` when the target is not installed.
fn example_component() -> Option<&'static PathBuf> {
    static BUILT: OnceLock<Option<PathBuf>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let package = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)?
                .join("examples/wasm-component");
            let target = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .parent()
                .expect("target directory")
                .join("wasm-guest");

            let status = Command::new(env!("CARGO"))
                .current_dir(&package)
                .env("CARGO_TARGET_DIR", &target)
                .args([
                    "build",
                    "--release",
                    "--target",
                    "wasm32-unknown-unknown",
                ])
                .status()
                .expect("spawn cargo for the example component");
            if !status.success() {
                // The usual cause is a missing target; the test reports and
                // skips rather than failing the whole suite on toolchain setup.
                eprintln!("skipping: the example wasm component did not build");
                return None;
            }
            let wasm = target
                .join("wasm32-unknown-unknown")
                .join("release")
                .join("cairn_wasm_hello.wasm");
            wasm.is_file().then_some(wasm)
        })
        .as_ref()
}

#[test]
fn the_example_component_reads_a_declared_key_and_is_denied_an_undeclared_one() {
    let Some(wasm) = example_component() else {
        eprintln!("skipped: run `rustup target add wasm32-unknown-unknown`");
        return;
    };

    let dir = component(
        "acme.wasm-hello",
        &std::fs::read(wasm).expect("read example wasm"),
        r#""injects": [{"key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1"}]"#,
    );
    let extension = open(&dir).expect("the example component loads");
    let host = with_snapshot();

    let outcome = extension.on_load(&host).expect("activation succeeds");
    assert_eq!(outcome.provided.len(), 1);
    let provided = &outcome.provided[0];
    assert_eq!(provided.key, "acme.wasm-hello/greeting@1");

    // The component reports what the host told it: the declared read returned
    // bytes, the undeclared one came back as EXT_ERR_DENIED (-2).
    let payload = &provided.value.payload;
    assert_eq!(payload["undeclared_read"], -2, "undeclared reads must be refused");
    assert!(
        payload["snapshot_bytes"].as_u64().unwrap_or(0) > 0,
        "the declared key must resolve: {payload}"
    );
    assert!(payload["manifest_bytes"].as_u64().unwrap_or(0) > 0);

    // The guest's own diagnostics arrive through the host log.
    let logs = host.logs();
    assert!(
        logs.iter().any(|(_, line)| line.contains("bindings written")),
        "the component's log line is captured: {logs:?}"
    );

    extension.on_unload(outcome.handle);
    let logs = host.logs();
    assert!(
        logs.iter().any(|(_, line)| line.contains("unloading")),
        "cairn_on_unload runs before the instance is dropped: {logs:?}"
    );
    // The example reads a binding from `cairn_on_unload` on purpose. Bindings
    // are withdrawn by then, so the import must refuse — and the instance must
    // still exist, because the read happens in freedom, not in a freed frame.
    assert!(
        !logs
            .iter()
            .any(|(_, line)| line.contains("teardown read returned")),
        "a guest must not read bindings while unloading: {logs:?}"
    );

    // Every activation is a fresh instance; a second load gets a fresh handle
    // and starts from an empty heap.
    let again = extension.on_load(&with_snapshot()).expect("reload succeeds");
    assert_ne!(again.handle, outcome.handle);
    extension.on_unload(again.handle);
}

#[test]
fn a_component_that_exports_no_memory_is_refused_before_it_runs() {
    let dir = text_module(
        "acme.nomem",
        r#"(module
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 0))
            (func (export "cairn_on_load") (param i32 i32 i32 i32) (result i32) (i32.const 0))
        )"#,
        "",
    );
    let error = expect_failure(open(&dir), "no memory, no load");
    assert!(
        error.to_string().contains("linear memory"),
        "the error says what is missing: {error}"
    );
}

#[test]
fn a_component_that_misses_a_required_export_is_refused_before_it_runs() {
    let dir = text_module(
        "acme.noabi",
        r#"(module
            (memory (export "memory") 1)
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 0))
        )"#,
        "",
    );
    let error = expect_failure(open(&dir), "missing export must be caught at scan time");
    assert!(
        error.to_string().contains("cairn_on_load"),
        "the error names the missing export: {error}"
    );
}

#[test]
fn a_component_may_provide_nothing() {
    let dir = text_module(
        "acme.empty",
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 2048) "[]")
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cairn_on_load") (param $mp i32) (param $ml i32) (param $op i32) (param $cap i32) (result i32)
                (if (i32.eqz (local.get $cap)) (then (return (i32.const 2))))
                (i32.store8 (local.get $op) (i32.load8_u (i32.const 2048)))
                (i32.store8 (i32.add (local.get $op) (i32.const 1)) (i32.load8_u (i32.const 2049)))
                (i32.const 2))
        )"#,
        "",
    );
    let extension = open(&dir).expect("loads");
    let outcome = extension.on_load(&with_snapshot()).expect("activates");
    assert!(outcome.provided.is_empty(), "an empty binding set is legal");
    extension.on_unload(outcome.handle);
}

// ---------------------------------------------------------------------------
// Containment
// ---------------------------------------------------------------------------

#[test]
fn a_module_that_wants_wasi_cannot_even_instantiate() {
    let dir = text_module(
        "acme.files",
        r#"(module
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cairn_on_load") (param i32 i32 i32 i32) (result i32)
                (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 0) (i32.const 0)))
                (i32.const 0))
        )"#,
        "",
    );
    let extension = open(&dir).expect("the module is well-formed; it just asks for too much");
    let error = extension
        .on_load(&with_snapshot())
        .expect_err("a WASI import has nothing to resolve to");
    let message = error.to_string();
    assert!(
        message.contains("wasi_snapshot_preview1") && message.contains("fd_write"),
        "the error names the import that was refused: {message}"
    );
}

#[test]
fn a_runaway_loop_traps_on_the_instruction_budget() {
    let dir = text_module(
        "acme.spin",
        r#"(module
            (memory (export "memory") 1)
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cairn_on_load") (param i32 i32 i32 i32) (result i32)
                (loop $forever (br $forever))
                (i32.const 0))
        )"#,
        "",
    );
    let extension = open(&dir).expect("loads");
    let started = std::time::Instant::now();
    let error = extension
        .on_load(&with_snapshot())
        .expect_err("an endless loop must not return");
    let elapsed = started.elapsed();
    assert!(
        error.to_string().contains("fuel"),
        "the failure is the instruction budget running out, not a hang: {error}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "the budget bounds the damage; it took {elapsed:?}"
    );
}

#[test]
fn a_reply_that_is_not_json_is_rejected() {
    // Writes one byte and claims 64: the host reads exactly what was claimed,
    // and the resulting garbage is rejected as bad JSON instead of being
    // trusted because the component said so.
    let dir = text_module(
        "acme.liar",
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 2048) "[{\"key\":\"acme.liar/greeting@1\",\"schema\":\"acme.liar/greeting.v1\"}]")
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 4096))
            (func (export "cairn_on_load") (param $mp i32) (param $ml i32) (param $op i32) (param $cap i32) (result i32)
                (i32.store8 (local.get $op) (i32.load8_u (i32.const 2048)))
                (if (i32.eqz (local.get $cap)) (then (return (i32.const 64))))
                (i32.const 64))
        )"#,
        "",
    );
    let extension = open(&dir).expect("loads");
    let error = extension
        .on_load(&with_snapshot())
        .expect_err("the reply must be rejected");
    assert!(
        error.to_string().contains("malformed bindings"),
        "the error says the reply was not the JSON it claimed: {error}"
    );
}

#[test]
fn an_out_of_range_offset_does_not_read_past_the_instance_memory() {
    let dir = text_module(
        "acme.escape",
        r#"(module
            (memory (export "memory") 1)
            (func (export "cairn_abi_version") (result i32) (i32.const 1))
            (func (export "cairn_alloc") (param i32) (result i32) (i32.const 1024))
            (func (export "cairn_on_load") (param $mp i32) (param $ml i32) (param $op i32) (param $cap i32) (result i32)
                (if (i32.eqz (local.get $cap)) (then (return (i32.const 70000))))
                (i32.const 70000))
        )"#,
        "",
    );
    let extension = open(&dir).expect("loads");
    // The module has one 64 KiB page and `cairn_alloc` hands back 1024, so a
    // 70000-byte reply cannot fit; the host's read fails rather than walking
    // off the end of the instance's memory.
    let error = extension
        .on_load(&with_snapshot())
        .expect_err("an out-of-bounds read must fail");
    assert!(
        error.to_string().contains("linear memory"),
        "the error explains the bounds failure: {error}"
    );
}

#[test]
fn a_wasm_module_is_refused_unless_it_is_pinned() {
    // WebAssembly has no Authenticode signature, so "signed" is not on the
    // table: a module is either the exact bytes the user named, or it is
    // allowed wholesale by policy.
    let dir = component_with_trust(
        "acme.wasm-pin",
        b"\0asm\x01\0\0\0",
        "",
        Some(r#"{"sha256": []}"#),
    );
    let error = expect_failure(open(&dir), "an unpinned module must not load");
    let message = error.to_string();
    assert!(message.contains("not pinned"), "the error says why: {message}");

    let digest = cairn_ext::trust::sha256_hex(b"\0asm\x01\0\0\0");
    std::fs::write(dir.join("trust.json"), format!(r#"{{"sha256": ["{digest}"]}}"#))
        .expect("pin the module");

    // The bytes above are not a valid module, so it still fails — but now on
    // the module, which proves the pin itself was accepted.
    let error = expect_failure(open(&dir), "a pinned but malformed module still fails");
    assert!(
        !error.to_string().contains("not pinned"),
        "the pin is accepted before the module is compiled: {error}"
    );
}

#[test]
fn the_example_component_reports_how_its_code_was_authenticated() {
    let Some(wasm) = example_component() else {
        eprintln!("skipped: run `rustup target add wasm32-unknown-unknown`");
        return;
    };
    let bytes = std::fs::read(wasm).expect("read example wasm");
    let digest = cairn_ext::trust::sha256_hex(&bytes);
    let dir = component_with_trust(
        "acme.wasm-hello",
        &bytes,
        r#""injects": [{"key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1"}]"#,
        Some(&format!(r#"{{"sha256": ["{digest}"]}}"#)),
    );
    let extension = open(&dir).expect("pinned example loads");
    let verdict = extension.trust().expect("a module loader always reports its verdict");
    assert_eq!(verdict.kind, TrustKind::Sha256Pinned);
    assert!(verdict.label().contains("pinned"), "{}", verdict.label());
}
