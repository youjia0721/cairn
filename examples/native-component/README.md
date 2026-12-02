# Native component example

A component that is not linked into the host. It is a `cdylib` exporting
`cairn_extension_v1` (see `crates/cairn-ext-sample`), and this directory holds
the manifest that points at it.

## Try it

```powershell
cargo build -p cairn-ext-sample
mkdir extensions\acme.native
copy examples\native-component\manifest.json extensions\acme.native\manifest.json
copy target\debug\cairn_ext_sample.dll extensions\acme.native\
```

Start Cairn. **Extend → Extensions** shows `acme.native` with a `native` badge
and the module file name. Disable it and the module is unloaded from the
process; enable it and a fresh activation happens — no restart either way.

The same steps work against the installed build: put the directory under
`%LOCALAPPDATA%\Programs\Cairn\extensions\`.

## What it demonstrates

- The manifest, keys, schema checks and byte protocol are the same ones the
  in-process components use. Only the loader differs.
- `on_load` performs a size query (`out_cap == 0`) before writing, and reads
  `cairn.host/cluster-snapshot@1` through the host vtable. An undeclared key
  would be refused by the host, not by convention.
- `track` registers an inverse that runs before `on_unload`; the library stays
  mapped until `on_unload` returns, so the callback never points at freed code.

## What it does not demonstrate

There is no sandbox. The DLL runs in-process with the host's own authority and
can do anything the process can do. `.wasm` modules are rejected in this build,
and manifests are not signed.
