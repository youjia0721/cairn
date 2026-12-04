# Cairn

**A Kubernetes IDE.** Written in Rust with
[GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), using interface
components from [GPUI Kit](https://github.com/longbridge/gpui-kit). Its architecture is a
direct implementation of one paper: *A Programming Paradigm for Spatiotemporal
Composability*.

**English** | [简体中文](README.zh-CN.md)

Cairn is not "yet another k9s skin". It treats two mechanisms from that paper as
load-bearing walls:

- **Revertible effects** — every panel you open, every watch, every subscription is an
  effect registered in a context, carrying its own inverse. Closing a panel requires no
  "cleanup code" and leaves no residue: the runtime walks the inverses back in LIFO order.
- **Reactive coeffects** — every panel declares what it needs (`cluster`, `catalog`) and
  the runtime decides when it activates and when it retires. Disable the cluster
  component and every panel loses its dependency in the same instant; enable it again and
  they all come back. The process never restarts.

This is not a metaphor. `crates/cairn-core` is the runtime from §3–§5 of the paper, and
`crates/cairn-app` is its first real application.

> **Contributors and AI agents must read [AGENTS.md](AGENTS.md)** before changing
> anything. It is written in Chinese and is the binding contract: the five axioms,
> anti-patterns, the self-check list, and the known deviations.

---

## Install

### Windows installer (recommended)

Download **`Cairn-0.1.1-windows-x64-setup.exe`** from
[Releases](https://github.com/youjia0721/cairn/releases/latest) and run it.

- Installs per user into `%LOCALAPPDATA%\Programs\Cairn` — no administrator rights, no UAC
  prompt.
- Creates a Start-menu shortcut (desktop shortcut is optional), registers an uninstaller
  in *Apps & features*, and can launch Cairn when it finishes.
- About 216 MB installed. The bundled CPython runtime for the AI assistant is most of it.

Requirements: **Windows 10 or 11, x64**. Rust, Python, `kubectl` and `helm` are *not*
required to start — Cairn ships its own Python for the AI panel, and only reaches for
`kubectl` / `helm` when you use exec, port-forward, or Helm write operations, saying so
plainly when they are missing.

### Portable

Unzip `Cairn-0.1.1-windows-x64-portable.zip` anywhere and run `Cairn.exe`. Keep the
`runtime/` and `extensions/` directories next to it: they are resolved relative to the
executable, not the working directory.

### From source

```bash
git clone https://github.com/youjia0721/cairn.git && cd cairn
./scripts/run.sh
```

Cairn connects to the `current-context` in your kubeconfig at startup, exactly like
`kubectl`. If there is no context, it starts **disconnected** and says why — it never
invents a cluster. To explore the interface without one, ask for the built-in simulated
cluster explicitly:

```bash
CAIRN_CONNECT=demo ./dist/Cairn.exe
```

> **One executable, no "demo build" and "real build".** The top-bar cluster chip always
> says `DEMO` or `LIVE`. Switching to a kubeconfig context turns every panel into real
> HTTP requests; if the API server cannot be reached, Cairn reports the error instead of
> pretending. See [Connecting to a real cluster](#connecting-to-a-real-cluster).

### Build environment (this checkout)

This machine has no MSVC linker, so the build targets `x86_64-pc-windows-gnu`:

- `rust-toolchain.toml` pins the toolchain;
- `.cargo/config.toml` points the linker at
  `D:\toolchain\mingw64\bin\x86_64-w64-mingw32-gcc.exe`;
- `scripts/build.sh` prepends MinGW's `bin` to `PATH` (gcc needs its own `ld.exe`);
- `crates/cairn-app/build.rs` embeds the icon and version resource with `windres` from the
  same toolchain. If `windres` is not found the build still succeeds, just without an
  icon — a cosmetic loss, never a broken artifact.

On a machine with Visual Studio Build Tools, delete the `[target...]` section of
`.cargo/config.toml` and set `rust-toolchain.toml` back to `stable`.

GPUI precompiles its HLSL **at build time** when debug assertions are off, and that is the
only shape of binary that can be shipped. With `debug-assertions = true` it compiles the
same shaders at *startup* from `$CARGO_MANIFEST_DIR/src/shaders.hlsl` — a path inside the
build machine's cargo registry — so the executable opens a window on the machine that
built it and fails with `Creating DirectX renderer` on every other PC. Release builds
therefore need `fxc.exe` from the Windows SDK: `scripts/build-release.ps1` locates it
(`PATH`, `D:\toolchain\fxc`, or the Kits directory) and stops with an explanation if it
cannot. The result is a self-contained 34 MB `target/release/cairn-app.exe`
(`dist/Cairn.exe` is that file) with no runtime dependency on the SDK, the cargo registry,
or the shader source.

### If the window does not open

`cairn: failed to open window: …` (most often ending in `Creating DirectX renderer`) is
the GPU layer refusing to start. Cairn draws through Direct3D 11, so it needs a display
driver that supports it — a VM, a Remote Desktop session, or a machine running the
Microsoft Basic Display Adapter fails here.

```bash
Cairn.exe --diagnose
```

prints the renderer facts without opening a window: the session type, the screen size,
whether `d3d11.dll` / `dxgi.dll` / `dcomp.dll` load, and whether the shaders were embedded
at build time. The same report, plus the full error chain, is appended to
`%APPDATA%\cairn\startup.log`; the failure dialog names that file. `GPUI_DISABLE_DIRECT_COMPOSITION=1`
rules out DirectComposition as the cause on a machine where the driver is otherwise fine.

## Interface

![Overview](docs/screens/overview.png)

A navigation rail on the left (Cluster / Workloads / Config / Network / Storage / Access /
Extend), a resource table in the middle, a detail drawer on the right, and a status bar
whose fiber count is live — you can watch every panel be a fiber.

- **Overview**: node health, running/failed pods, Deployment availability, CPU and memory
  levels, recent events.
- **Resource tables**: columns, sorting, filtering, namespace scoping and virtualised
  scrolling for any resource type (tens of thousands of rows stay responsive). The
  **Columns** menu in the toolbar shows and hides individual columns (Name is pinned);
  the choice is remembered per kind across restarts, and narrowing the window drops
  columns by available width instead of clipping them.
- **Detail drawer**: Metadata / Labels / Containers / Conditions / Rollout / Routing,
  highlighted YAML with **edit-then-Apply** (LIVE uses `PUT`, DEMO edits the local
  snapshot), and object events. Each Pod container gets its own card: state / restarts /
  image / ports / mounts / probes, requests and limits, live CPU and memory with a
  sparkline. Nodes show addresses, system info, taints, capacity/allocatable, conditions,
  CPU/memory/pod usage and the pods on that node.
  Common non-workload kinds have dedicated views too: Job/CronJob completions and
  schedule, Service selectors and matching pods, Ingress rules and TLS, RBAC
  rules/subjects, ConfigMap keys and values, Secret keys (masked by default, decoded
  locally on request), PVC/PV capacity and binding, HPA targets and current values.
  CronJob can be suspended/resumed with one click (LIVE uses `PATCH`) or run immediately;
  a Job can be rerun — both create a new object, because a Job's pod template is
  immutable. A Deployment's **Rollback** picks the previous revision from its own
  ReplicaSet history and replaces the whole pod template, exactly like
  `kubectl rollout undo` (LIVE uses `PUT`). No history, no button.
- **Logs panel**: LIVE pulls real container logs through `pods/log` (1 s tail polling)
  with container selection, Previous, and honest error text; DEMO uses a synthetic
  stream. Severity colouring, text filter, follow/pause, line count.
- **Create resource**: `Ctrl+K → New resource`, YAML template plus editor. LIVE `POST`s to
  the API server; DEMO only changes the in-memory snapshot and says so, including that
  "POST is an irreversible emission".
- **Port forwarding**: `Ctrl+K → Port forwards`. Each forward is a
  `cairn.net/port-forward@1` component fiber that injects `cluster` and ends its
  `kubectl port-forward` child process in `on_dispose`; stopping, closing the panel and
  disabling the cluster all go through the same `fiber.retire()`. Disabled on DEMO.
- **Helm**: reads releases straight from the cluster's Secrets
  (`helm.sh/release.v1`, gzip+base64), shows only the newest revision per release, colour
  codes status, keeps full revision history, and runs install / upgrade / rollback /
  uninstall through the local `helm` CLI (LIVE only, Uninstall asks twice, and the UI
  states that it cannot be undone).
- **Exec**: run a command inside a pod. Real clusters go through `kubectl exec`; without
  a cluster it is a simulated shell.
- **Catalog**: every resource type the cluster serves, grouped by category with object
  counts — including CRDs discovered through API discovery.
- **Composition**: the runtime's fiber inspector — state, declared coeffects, resolved
  provider, installed bindings, and an event stream. Disable the cluster component here
  and watch the entire interface respond.
- **Command palette**: `Ctrl+K`, type to search commands, resource kinds, and the real
  names, namespaces and labels of objects in the cluster (`svc` / `deploy` / `cm` aliases
  included). Enter opens the object, `↑`/`↓` moves. With several sessions open, the search
  covers **every** session's store, each hit names the session it lives in, and selecting
  a remote hit switches session before opening the drawer; ties go to the current session.
- **Multi-cluster hotbar**: each cluster session is its own root context — its own fibers,
  watches, tabs, detail drawer and AI conversation. The bar under the top bar switches in
  one click without reconnecting or losing state; `+` opens a session from a kubeconfig
  context or the simulated cluster, `×` unloads every effect of that session in LIFO
  order.
- **Themes**: dark and light.
- **Collapsible sidebar**: `Ctrl+B`, which gives the space back to the table on narrow
  windows.

| | |
|---|---|
| ![Resource table](docs/screens/pods.png) | ![Detail drawer](docs/screens/detail.png) |
| Resource table: columns adapt to width, rows are virtualised | Detail drawer: metadata, YAML, events, actions |
| ![Composition inspector](docs/screens/composition.png) | ![Catalog](docs/screens/catalog.png) |
| Composition inspector: every panel is a fiber | Catalog: everything the cluster serves |
| ![Helm](docs/screens/helm.png) | ![Exec](docs/screens/exec.png) |
| Helm: reads release Secrets, writable on LIVE | Exec: kubectl backend, or the built-in shell |
| ![Column menu](docs/screens/columns.png) | ![Deployment rollback](docs/screens/rollback.png) |
| Columns: show/hide per kind, remembered | Deployment: rollback from ReplicaSet history |

## Connecting to a real cluster

`cairn-kube` contains a real API client (`client.rs` / `live.rs`):

- it reads the same kubeconfig and authenticates the way `kubectl` does: a client
  certificate (inline or from a file, with relative paths resolved against the kubeconfig
  that contains them), a bearer token (inline or from `tokenFile`), basic auth, the stored
  token of an `auth-provider` block, or an **`exec` credential plugin** — `aws eks
  get-token`, `gke-gcloud-auth-plugin`, `kubelogin`, `oidc-login` and friends are run as
  the vendor ships them, and their token is refreshed when it expires;
- it lists 22 resource kinds through `api/v1` and `apis/<group>/<version>` paths;
- every 3 seconds it takes a full snapshot (list, then replace that kind's snapshot). When
  the server is unreachable it backs off to 6 seconds and surfaces the error in the status
  bar, the cluster chip and the settings page;
- connecting never blocks the window: credential resolution, discovery and the first
  snapshot run on a worker, and the pane says *connecting* until data arrives. A refused
  request names the credential that was sent — `credentials: bearer token · the kubeconfig
  token may have expired` — instead of a bare `401`.
- a kubeconfig it cannot read completely still lists its contexts: the parts that parse are
  kept, and Settings shows the file and the exact field that failed, because "0 contexts
  detected" is indistinguishable from having no kubeconfig at all.

Click the **cluster chip** in the top bar and pick a context, or use Settings → Cluster →
**Connect**. At startup Cairn uses the kubeconfig's `current-context`, like `kubectl`.
With no context at all it does **not** load the simulated cluster: it starts disconnected,
the overview explains why, and the chip says `disconnected`. `CAIRN_CONNECT` overrides
that:

```bash
CAIRN_CONNECT=<context-name> ./dist/Cairn.exe   # a specific context
CAIRN_CONNECT=auto ./dist/Cairn.exe             # the kubeconfig's current-context
CAIRN_CONNECT=demo ./dist/Cairn.exe             # the built-in simulated cluster
```

PowerShell:

```powershell
$env:KUBECONFIG = "C:\path\to\config"; $env:CAIRN_CONNECT = "auto"; .\dist\Cairn.exe
```

`auto` / `current` read `current-context` (falling back to the first context when it is
missing). A context that does not exist produces a message and the disconnected state —
never a silent fake success. The simulated cluster is reachable only explicitly:
`CAIRN_CONNECT=demo`, or `cairn-demo` in the cluster menu (`scripts/live-demo.py` and the
screenshot scripts take that explicit route). `KUBECONFIG` works too, so you can point
Cairn at a separate file without touching `~/.kube/config`.

**API discovery**: after connecting, Cairn walks `/api`, `/api/v1`, `/apis` and each
group's preferred version, registering the types the cluster actually serves. Custom
resources therefore appear in the Catalog and can be listed and synced. Type names are
interned to `&'static str` at runtime; the number of CRDs is bounded, so the leak is a
deliberate trade.

**Metrics**: CPU and memory come from metrics-server
(`/apis/metrics.k8s.io/v1beta1`), parsed with Kubernetes' own units (`123456789n` nanocores,
`150m` millicores, `512Mi`). The numbers are folded back onto the objects
(`metrics.cpu_millis` / `metrics.memory_mib`), so tables, node bars and the overview all
read the same source. The overview's CPU and memory cards each carry 60 samples (about
three minutes). Without metrics-server the card says "no metrics-server" instead of
drawing a flat line that pretends to be zero load.

**Writes**: Delete / Scale / Restart in the detail drawer really issue requests against a
live cluster — `DELETE`, a merge-patch on the `/scale` subresource, and a `restartedAt`
annotation on the pod template. Delete asks twice (the first click is a confirmation).
Without a cluster these change the local snapshot.

Limits, stated plainly: polling instead of watch (one request per list, deterministic
semantics, and no silently dead watch); `insecure-skip-tls-verify` is not supported (it
fails with a clear message asking for a CA); exec depends on a local `kubectl` and says so
when it is missing rather than pretending to have a terminal.

## Verifying the live path locally

You do not need a real cluster to exercise the LIVE code path. Cairn talks to a local API
endpoint through exactly the same code it uses in production — kubeconfig parsing,
`ureq`/`rustls`, `/api` discovery, 22-kind snapshots, metrics-server, DELETE and
merge-patch. The only difference is who answers the HTTP requests.

```bash
# Double-click dist/Cairn-live.bat, or from the repository root:
python scripts/live-demo.py --launch dist/Cairn.exe
```

The script:

- serves a standard Kubernetes JSON API on `127.0.0.1:16443` (with CRDs, Helm Secrets and
  metrics-server responses);
- writes a separate kubeconfig to `dist/.cairn-live/` and **does not touch** your
  `~/.kube/config`;
- starts Cairn with `KUBECONFIG` + `CAIRN_CONNECT=cairn-live`, so the chip says `LIVE`;
- prints every HTTP request Cairn makes, including the DELETE and PATCH issued by Delete /
  Scale / Restart in the drawer.

CPU and memory samples drift sinusoidally and one pod changes phase every 15 seconds, so
the 3-second poll brings server-side changes back into the UI. `--self-test` checks all 38
endpoints plus PATCH / POST / PUT (POST creates, PUT replaces, and the manifest stays in
server state for the next sync to observe). The boundary is stated honestly too: LIVE logs
go through the real `pods/log` HTTP path, but the demo server serves synthetic lines; exec
and port-forward need a local `kubectl`, Helm writes need a local `helm`, and both fail
with a message when missing; the demo server has no SPDY endpoint, so port-forward can
only be verified against a real cluster.

![LIVE mode: the LIVE chip, the version from /version, CPU and memory from metrics-server](docs/screens/live-mode.png)

## High-DPI and adaptive layout

GPUI's `viewport_size()` is already in **logical pixels**; the framework applies the
display scale during layout and painting. The workbench root uses `size_full()` and the
top bar, navigation, content and status bar split the remaining space with flex, so
resizing, maximising, and moving between monitors with different DPI all reflow through
the layout engine. There is no (and must not be) manual `scale_factor` arithmetic. The
table decides how many columns to show from the logical viewport width: narrow windows
show fewer columns instead of clipping them.

An early version pinned the root size to `viewport / scale_factor` inside `render`, which
shrank the whole workbench to 80% of the window at 125% scaling (leaving a margin at the
bottom right) and refused to reflow on resize. That compensation and its `CAIRN_NOFIT`
switch are gone.

![Maximised: content fills the screen and the table lays out all 9 columns](docs/screens/window-adaptive.png)

Narrow windows drop columns rather than cutting them in half (8 columns in the screenshot
below). `scripts/shot.ps1 -DpiAware` captures the full window in physical pixels; without
it, a process that does not declare DPI awareness only sees 1/1.25 of the window, which
hides exactly the bug you are looking for.

## Tests

```bash
cargo test -p cairn-core
```

12 tests that map directly onto the paper's theorems:

| Test | What it asserts |
|---|---|
| `effects_revert_in_lifo_order` | inverses run in LIFO order (the twist composite) |
| `temporal_composability_recovers_the_context` | unloading restores the pre-load context |
| `dependents_tear_down_before_their_provider_and_still_read_it` | dependents retire first and can still read the provider (Theorem 70) |
| `replacing_a_provider_reactivates_dependents` | a new provider identity (same value) reactivates dependents |
| `the_last_provider_restores_the_previous_binding` | withdrawing an override restores the binding it covered |
| `isolation_gives_two_contexts_independent_bindings` | isolated contexts do not interfere |
| `a_failing_component_leaves_nothing_behind` | a failed load rolls back its partial install |
| `a_dependent_waits_for_its_provider_instead_of_failing` | an unmet dependency waits rather than fails |
| `reconciliation_quiesces_where_a_fresh_load_would` | incremental reconciliation reaches the fresh-load fixpoint (Theorem 80) |
| `hot_swap_rolls_back_a_failed_reload` | a failed hot swap rolls back to the old configuration |
| `unloading_everything_leaves_no_residue` | a full unload leaves no fibers or bindings |
| `parent_unload_cascades_to_children` | unloading a parent cascades to its children |

`crates/cairn-kube` has 28 more, all against real data:

- `tests/live.rs` (6): a local `std::net` HTTP server answers on the real API paths,
  covering list parsing, a full sync replacing stale objects, CRD discovery, 404 surfaced
  as an error, an empty server treated as a configuration error, and metrics folded only
  onto objects that exist (never invented for one that does not).
- `tests/discovery.rs` (2): dynamic types produce the right paths; clearing them keeps the
  built-in types; interning the same name allocates once.
- 20 unit tests: Helm release Secret round-trip, ordinary Secrets not misdetected, only
  the newest of several revisions kept, corrupt payloads skipped, kubeconfig parsing and
  `current-context`, metric units (nanocores/millicores/whole cores, Ki/Mi/Gi/bytes),
  NodeMetricsList and PodMetricsList parsing (pod totals plus per-container detail written
  back to `metrics.containers`), rollout history selection (owner references only, newest
  revision below the current one, no target with a single revision), the whole-template
  replacement of a rollback, and the manifests generated by Job rerun / CronJob run-now
  (old controller-uid and selector removed). One assertion runs against the simulated
  cluster and checks that a demo Deployment really can find its previous revision.

`crates/cairn-ext` has 17 tests for the component boundary: key naming, schema/major
validation, manifests rejecting self-dependency, panel declaration validation, value
protocol round-trips (10 unit tests), plus cross-vendor composition over namespaced keys,
cascade teardown of dependents with `on_unload`, a new fiber on re-enable, no bindings
left after a failed load, capability denial and schema drift, and `hot_swap` rollback (7
composition tests).

`crates/cairn-ai` has 11: action-fence parsing and allow-list, Secret redaction, prompt
truncation, the DSH event protocol, a real echo-subprocess round-trip (including deltas),
Windows Credential Manager round-trip, bundled-runtime discovery, and component
load/retire/reload through `Loader::render`.
`cairn-app` has 15: `@` tokenisation (opens only at a word boundary, removing a mention
removes only that token), palette match scoring, session-title deduplication, and the
column-preference round-trip including corrupt-file fallback.
**83 tests in total across the workspace**, all passing.

## Architecture

```
crates/
  cairn-core/     the paper's runtime: context, effects, coeffects, fiber state machine, declarative loader
  cairn-kube/     the Kubernetes domain: object model, store, simulated cluster, kubeconfig
  cairn-ext/      the component boundary: manifest, key namespaces, value protocol, HostBridge
  cairn-ai/       the BYOK AI component: DSH SDK subprocess, chat state, action proposals
  cairn-ui/       theme and widget library (table, tabs, code view, log view, text box)
  cairn-app/      the IDE itself: workbench, navigation, panels, inspector
```

Dependencies point one way: `cairn-app → cairn-ui → (nothing)`,
`cairn-app → cairn-kube → cairn-core`, `cairn-app → cairn-ext → cairn-core`,
`cairn-app → cairn-ai → cairn-ext`. `cairn-core` does not know GPUI, `cairn-ui` does not
know Kubernetes, and `cairn-ai` does not know GPUI.

Details in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Extensions

Cairn lets outside developers add components following
[docs/EXTENSIONS.md](docs/EXTENSIONS.md), **without changing any `cairn-core`
semantics**: the bridge translates a manifest into an ordinary `Component`, so at runtime
it is a normal fiber, equal in standing to `kube:cluster` — it declares `inject`, installs
bindings with `ctx.set`, and withdraws them in LIFO order on `retire()`. The host offers
no privileged extension point, only domain vocabulary.

- A component is a JSON manifest plus code implementing `Extension` (`on_load` /
  `on_unload`).
- Keys look like `vendor.package/name@major`; values are `schema + JSON`, so no Rust type
  crosses the boundary.
- `inject` is a capability request: an undeclared read is denied at load time.
- `Loader::render` reconciles the configuration tree; enabling or disabling one component
  only flips that `Entry`'s `disabled` flag and does not rebuild unrelated components.

There are two sample manifests under `extensions/` (the same ones ship in
`dist/extensions/`). **Extend → Extensions** lists them and lets you enable or disable
each; disabling `acme.hello` retires `acme.report`, which depends on it, in the same pass —
and re-enabling brings it back without restarting the process. The host's own
`cairn.host/cluster-snapshot@1` uses the same protocol, published by an ordinary component
that injects `cluster`, so third parties need no special API to read the cluster snapshot.
Screenshots: [Extensions panel](docs/screens/extensions.png) (both active),
[after disabling the provider](docs/screens/extensions-cascade.png) (the dependent goes
`pending`, fibers 7→6, no restart).

Components now load from code the host never compiled, in two flavours.

A manifest with `module` naming a `.dll` beside it goes through the **native loader**: the
file is resolved inside the component's own directory, its `cairn_extension_v1` export is
called, and on unload the component's inverses run, then `on_unload`, then `FreeLibrary` —
the same load-effect/unload-inverse shape the core uses for everything else.
`cargo build -p cairn-ext-sample` produces a working example, and
`crates/cairn-ext/tests/native_loader.rs` asserts the module really leaves the process
afterwards. Native code runs **in-process with the host's trust**; it is not a sandbox.

A manifest naming a `.wasm` goes through the **WASM loader**, which is one. The linker
exposes exactly two imports, `cairn.host_get` (a declared key, same size-query protocol)
and `cairn.host_log` — no WASI, no clock, no randomness, no threads. A module that imports
`wasi_snapshot_preview1` does not fail a policy check; it cannot instantiate, because the
host has no such function to hand over. Each activation gets a fresh instance, so unload
is `drop` and nothing survives it: no handle table, no leak, no half-loaded state after a
failure. Two budgets bound the blast radius: 64 MiB of linear memory and 200M
instructions per host→guest call, so `loop (br 0)` traps instead of hanging the UI.
`examples/wasm-component` is a dependency-free implementation of the ABI (build it with
`rustup target add wasm32-unknown-unknown`), and `crates/cairn-ext/tests/wasm_loader.rs`
loads it for real: the declared key resolves, an undeclared one comes back denied, a WASI
importer and an endless loop both fail.

Neither loader runs code just because it is there. `extensions/trust.json` is the policy
for that directory: with no file, a dynamic component must carry an Authenticode signature
the OS trusts (`.dll`) or a pinned SHA-256 (`.wasm` — WebAssembly has no OS-level
signature), and `"allow_unsigned": true` is the explicit, per-directory exception. The
check runs *before* `LoadLibraryExW` and before compilation; a signature inspected after
the code is already in the process would be a report, not a gate. A malformed
`trust.json` falls back to strict, so a typo can only make loading harder.

Containment is still not authenticity: a correctly signed component can return wrong
values, and a buggy one can burn its instruction budget on every call.

A third party still does not ship GPUI code, but it can ship a real panel. A manifest
panel either names a host renderer (`cairn.chat`) or a `view` key whose value is a small
JSON tree — `heading`, `text`, `badge`, `divider`, `column`, `row`, `list`, `key_value`,
`group`, each with a `tone` token and a `gap` — and the host interprets it. Tokens, not
pixels: the component says "warning", the host decides what warning looks like, which is
both why third-party panels match the rest of the app and why the tree is safe to render.
`cairn_ext::view::parse` bounds depth, node count and text length, and there are no event
handlers: a panel is a pure function of what is currently bound. The bundled
`acme.hello` component ships one — open **Extend → Component status**.

## AI assistant (BYOK)

**Extend → AI Assistant** is a first-party component (`cairn.ai.assistant`) wired through
the same extension specification: its manifest declares a panel, `cairn.ai/session@1`, and
irreversible model requests; the code is an ordinary component, so disabling it means
`retire()` plus closing the DSH child process.

- **Runtime included**: `runtime/python` contains CPython 3.12 + `deepseek-harness-sdk` +
  the DSH runtime. Activate the component and it works — no download, no system
  Python/pip, no separate install. Ship the whole `dist/` directory (exe + `runtime/` +
  `extensions/`), not just the exe; the installer does this for you.
- **Copilot-style dock**: the robot icon in the top bar toggles the right-hand AI panel.
  The workbench is a flex child, so it narrows instead of being covered. The close button
  collapses the panel and keeps the conversation.
- **BYOK**: the key goes into Windows Credential Manager (DPAPI), never into project
  files or logs; it is read once when the managed DSH subprocess starts. `DEEPSEEK_API_KEY`
  is also honoured.
- **Four API protocols**: choose Anthropic Messages, OpenAI Chat Completions, OpenAI
  Responses or Gemini API. The protocol selects the request suffix and auth header
  (`x-api-key` at `/v1/messages`, `Authorization: Bearer` at `/v1/responses`, …), so a
  gateway is configured by selection rather than by guessing which client it wants.
  Context window and maximum output tokens are configurable per model. The non-secret
  configuration persists under `%LOCALAPPDATA%\Cairn\ai\config.json`; the key does not.
- **`@` references**: typing `@` opens a cluster resource picker filtered by
  name/namespace/kind (`@ledger`, `@payments/ledger`); attached resources become chips and
  their YAML (Secrets redacted) travels with the question. With nothing attached, Cairn
  sends a cluster summary, unhealthy pods and Warning events instead.
- **Token-by-token streaming**: consumes the runtime's `assistant/attempt` text chunks (and
  the older `assistant/chunk` shape), so the reply appears as it is generated. A failed turn
  is reported with its HTTP status and message instead of an empty bubble.
- **Fenced actions**: the model may only propose `delete` / `restart` / `scale`, rendered
  as action cards. The first click arms, the second executes. Live clusters issue real API
  writes; the simulator only changes memory and says so. The §6.1 boundary is stated as it
  is: once it is sent, it cannot be undone, and there is no rollback button.

Full setup, action allow-list, security boundaries and unimplemented items are in
[docs/AI.md](docs/AI.md). You can verify the interface without a key:
`CAIRN_AI_ECHO=1` returns a clearly labelled offline echo and never calls a model.

Screenshots: [Copilot-style dock](docs/screens/ai-dock.png),
[BYOK / bundled runtime](docs/screens/ai-byok.png), [DSH ready](docs/screens/ai-ready.png),
[@ resource reference](docs/screens/ai-mention.png),
[token streaming](docs/screens/ai-streaming.png),
[Pod containers and metrics](docs/screens/pod-containers.png),
[Node detail and pods](docs/screens/node-details.png),
[offline echo](docs/screens/ai-assistant.png),
[the AI component in Extensions](docs/screens/extensions-ai.png).

## Scope and boundaries

Implemented: the main Freelens-style workbench, resource browsing, details, YAML, events,
logs, Catalog, command palette, composition inspector, themes, and live data from the
simulated cluster; real cluster connection (kubeconfig / TLS / discovery / snapshot
polling / metrics-server / writes) with a one-step `DEMO` / `LIVE` switch; third-party
components (manifests, value protocol, capability mediation, declarative enable/disable,
Extensions panel); per-container pod metrics; a BYOK AI assistant (DSH SDK, context
attachment, fenced action proposals); YAML edit/Apply and Create (real `PUT` / `POST`);
port forwarding through `kubectl` (mounted as a component fiber); and Helm
install/upgrade/rollback/uninstall through the local `helm` CLI (read-only on DEMO).

Not implemented, stated honestly:

- **A real PTY terminal**: the Exec panel runs one command at a time (`sh -c`). No cursor
  addressing, no full-screen applications (`vim`, `top`), no window-size negotiation.
  Doing it properly needs SPDY/WebSocket multiplexing plus a terminal emulator — a
  subsystem of its own. Port forwarding works but goes through the `kubectl` subprocess,
  not a built-in SPDY client.
- **Built-in SPDY / Helm template engine**: port forwarding and Helm writes delegate to
  the local `kubectl` / `helm` CLIs. They are genuinely functional and fail honestly when
  the CLI is missing, but Cairn implements neither SPDY multiplexing nor Helm's chart
  rendering and three-way merge. Both are disabled on DEMO rather than simulated.
- **Sandboxing**: `.wasm` components get a real execution boundary (no WASI, two
  capability-checked imports, bounded memory and instruction budget), but `.dll`
  components do not: they run in-process with the host's trust, and only a process
  boundary would change that. Authenticity is separate and weaker: a `.dll` needs a valid
  Authenticode chain or a pinned hash, a `.wasm` can only be pinned, and neither says
  anything about what the code computes.
- **Third-party custom interfaces**: components provide capabilities and data; the host
  renders the UI. A declarative panel covers most of what a custom view was wanted for;
  anything beyond that still needs either a new node type in the schema or a controlled
  view-factory registration, and the latter would make the host a plugin runtime.

All of these sit inside the component boundary: adding them does not require changing
`cairn-core`. That is the point of the layering.

A feature-by-feature comparison with Freelens 2.1 — which of its designs are worth
borrowing, which would conflict with the component model, and a suggested order — is in
[docs/FREELENS.md](docs/FREELENS.md).

---

## License

[Apache License 2.0](./LICENSE). Redistributing or publishing a modified version requires
keeping the `LICENSE` file at the root.
