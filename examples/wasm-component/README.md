# A sandboxed component

This is a complete Cairn component in WebAssembly: one provided key, one
declared inject, and a hard answer to the question "what can it reach".

## Build

```text
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
```

The crate has no dependencies, so that is the whole toolchain requirement.

## Install

Create a directory under `extensions/` next to `Cairn.exe`:

```text
extensions/
  acme.wasm-hello/
    manifest.json
    component.wasm      <- cp target/wasm32-unknown-unknown/release/cairn_wasm_hello.wasm
```

`manifest.json` is the one in this directory. It names `component.wasm` in
`module`, which is what selects the WASM loader.

## Pin it

WebAssembly has no Authenticode signature, so the host will not run an unpinned
module unless the directory allows it:

```json
// extensions/trust.json
{ "sha256": ["<sha256 of component.wasm>"] }
```

With no `trust.json` at all the policy is strict. `{ "allow_unsigned": true }`
is the escape hatch for a directory you control; the Extensions panel keeps
saying `unsigned (allowed by trust.json)` afterwards.

## What it demonstrates

- `cairn.host_get` on a declared key (`cairn.host/cluster-snapshot@1`) with the
  two-pass size query.
- The same call on an undeclared key, refused with `-2`, reported inside the
  component's own value so the refusal is visible in the UI.
- `cairn.host_log` for a diagnostic line.

## What it cannot do

Anything the import list does not name. There is no WASI in the host's linker,
so `std::fs`, sockets and threads have nothing to link against — a module that
imports `wasi_snapshot_preview1` fails to instantiate rather than failing a
permission check. That is the point: the sandbox is the absence of a capability,
not a policy consulted at runtime.
