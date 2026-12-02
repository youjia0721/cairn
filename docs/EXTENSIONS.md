# Cairn 第三方组件接入规范 v1

> 适用版本：`cairn-ext` 0.1 / ABI v1
> 依据：*A Programming Paradigm for Spatiotemporal Composability* §5.3、§6.1、§6.3、§6.4、§6.6

## 0. 这套规范承诺什么

Cairn 的运行库 `cairn-core` 把「组件」定义为 `(依赖声明, 提供的键, 带逆操作的效应函数)`。
你写的组件接入后，**和内置的 `kube:cluster`、`kube:catalog` 完全平权**：同样是 fiber，
同样按 `inject` 决定激活/退场，同样用 `ctx.set` 安装绑定，同样在 `retire()` 时被 LIFO 撤回。
宿主不提供任何特权扩展点，只提供领域词汇。这正是论文 §6.3 所说的：

> On the host side, the bridge is an ordinary fiber whose capabilities can be attenuated.

本规范**不修改 `cairn-core` 的任何语义**。新增的只是边界层 `cairn-ext`：把外部声明
（manifest）和外部值（schema + 字节）翻译成核心已有的 `Component` / `HostBinding`。

## 1. 快速开始

一个组件由两样东西构成：一个 JSON manifest，一段实现 `Extension` 的代码。

`extensions/acme.hello.json`：

```json
{
  "name": "acme.hello",
  "version": "1.0.0",
  "description": "Publishes a greeting built from the host's cluster snapshot.",
  "provides": [
    { "key": "acme.hello/greeting@1", "schema": "acme.hello/greeting.v1" }
  ],
  "injects": [
    { "key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1" }
  ],
  "capabilities": ["cluster.read"],
  "external_effects": [],
  "entry": "acme.hello.provider"
}
```

```rust
use cairn_ext::{Extension, ExtensionHandle, HostApi, LoadOutcome, Provided, ExtError, ExtValue};
use cairn_ext::manifest::ExtensionManifest;
use serde_json::json;

pub struct Hello {
    manifest: ExtensionManifest,
}

impl Extension for Hello {
    fn manifest(&self) -> &ExtensionManifest { &self.manifest }

    fn on_load(&self, host: &HostApi) -> Result<LoadOutcome, ExtError> {
        let snapshot = host.get("cairn.host/cluster-snapshot@1")?;   // 只能读声明过的键
        let objects = snapshot.payload.get("objects").and_then(|v| v.as_u64()).unwrap_or(0);
        Ok(LoadOutcome {
            handle: 1,                                                // 你自己管理的句柄
            provided: vec![Provided {
                key: "acme.hello/greeting@1".into(),
                value: ExtValue::new("acme.hello/greeting.v1",
                                     json!({ "message": "hello", "objects": objects })),
            }],
        })
    }

    fn on_unload(&self, handle: ExtensionHandle) {
        // 释放 handle 指向的线程、连接、注册项。必须幂等，且不得抛错。
    }
}
```

宿主把 `entry` 与实现配对，生成 `Entry`，交给 `Loader::render`。之后无需任何额外代码：
提供者消失时依赖者自动退场，重新出现时自动重装，进程不重启。

## 2. Manifest 字段

| 字段 | 必填 | 含义 |
|---|---|---|
| `name` | 是 | 点分小写标识，至少两段，如 `acme.hello`。作为 `ext/<name>` 的装载器 id |
| `version` | 是 | `major.minor.patch`。参与 `ConfigValue` 指纹，变化会触发重建 |
| `description` | 否 | 界面说明 |
| `provides` | 否 | 本组件要安装的键及 schema |
| `injects` | 否 | 本组件依赖的键及期望 schema；等价于核心的 `inject`，也是能力请求 |
| `panels` | 否 | 贡献给工作台的面板；`id` / `title` / `icon` / `renderer`，见 §4.1 |
| `capabilities` | 否 | 供编排器加载时审查的附加能力标签 |
| `external_effects` | 否 | 跨越系统边界、不可自动撤回的副作用说明（§6.1） |
| `entry` | 否 | 实现标识；缺省等于 `name` |
| `disabled` | 否 | 管理性停用；值为 `true` 时不创建 fiber |

校验在**运行前**完成：名称与版本格式、key 命名、schema 与 `@major` 一致、
`provides` 去重、禁止自依赖。校验失败只记录一条错误，不影响其他组件或宿主。

## 3. Key 命名与版本

格式固定为 `<vendor.package>/<name>@<major>`，例如 `acme.telemetry/metrics@2`。

- 命名空间至少含一个点，全部小写；`name` 段允许小写字母、数字、`_`、`-`。
- **禁止无命名空间的短名**（`cluster`、`catalog`、`ui/pane` 为宿主保留）。
- `@major` 是兼容性标记；对应的 schema 必须以 `.v<major>` 结尾。
- 键名一经注册会驻留进程（`Box::leak`），因为核心的 `Key = &'static str` 无法回收。
  这是 P1 唯一不能完整撤回的「符号注册」，如实声明，不假装可逆。

命名空间的必要性直接来自论文 §6.6：只有名义链接（按 key 名）会产生
**接口漂移**（同 key 换了接口）和 **key 碰撞**（两个作者用同名表达不同东西）。
本规范用命名空间 + major + schema 校验在工程上缓解，但论文也指出统一的
结构兼容模型仍是开放问题——因此**不要依赖运行库替你做语义兼容判断**。

## 4. 值协议

跨边界的值一律是 `ExtValue { schema: String, payload: serde_json::Value }`。

- 禁止把 Rust 类型、`Arc<dyn Any>`、`TypeId` 或 GPUI 实体传给宿主。
  这些没有稳定的 C 表示，跨动态库时 `downcast` 不可靠。
- 宿主把 `ExtValue` 包装成具体类型 `HostBinding` 存入核心的 store；
  组件侧永远只看得到 `ExtValue`。
- 消费者声明的 schema 与提供者实际 schema 必须**逐字相等**，否则桥接层拒绝激活，
  而不是把错误的形状传进组件。
- ABI 预留的是字节缓冲区（`abi::HostVtableV1::get`），所以将来换成 CBOR / 自定义编码
  不需要修改 manifest 或生命周期契约。

宿主自己提供的 `cairn.host/cluster-snapshot@1` 也走同一协议，由 `cairn-app` 里一个
**普通组件**（`inject(["cluster"])`）发布。第三方不需要任何特殊 API 就能读集群快照。

### 4.1 面板贡献（P1）

组件可以在 manifest 里声明工作台面板：

```json
"panels": [
  { "id": "assistant", "title": "AI Assistant", "icon": "bot", "renderer": "cairn.chat" }
]
```

- `id` 在组件内唯一；`title` 是导航与标签页的标题；`icon` 是 Lucide 图标名（可省略）。
- `renderer` 是**宿主已编译的通用渲染器**，不是厂商名。当前只有 `cairn.chat`；
  任何声明它的扩展都会得到同一个聊天面板。未注册的 renderer 会显示一个明确的占位页，
  而不是假装面板存在。
- 面板仍然由 manifest 声明、出现在 Extensions 面板里，并随 `Entry::disabled` 一起启停。
  宿主没有为某个扩展名写分支；`views::create` 只看 renderer id。
- **P1 的限制如实说明**：renderer 必须编进宿主，第三方无法只丢一个 JSON 就新增任意界面。
  P2 会用声明式视图协议替代，`panels` 字段与生命周期契约保持不变。

一个完整的例子是 `extensions/cairn.ai.assistant.json` 与 `crates/cairn-ai`：它声明面板、
BYOK 能力和「模型请求不可撤回」的 external effect，代码仍是普通组件（见 `docs/AI.md`）。

## 5. 生命周期契约

| 阶段 | 触发 | 你要做 |
|---|---|---|
| `on_load` | 所有 `injects` 都解析到提供者之后 | 返回一个 `u64` handle 和要安装的 `provided` 列表 |
| `on_unload` | `retire()` / 配置变更 / 提供者消失 / 进程退出 | 释放 handle 指向的全部资源 |

硬规则：

1. **不要自己持有 `Context`，也不要自己注册绑定。** 返回 `provided`，由桥接层用
   `ctx.set` 安装——`set` 本身是可回滚效应，卸载时自动 withdraw 并还原被覆盖的旧绑定。
2. **所有资源都要能被 `on_unload` 撤回**：线程、定时器、文件句柄、订阅、全局表项。
   论文 §5.1.1 与本项目的 `docs/ARCHITECTURE.md` §5 都写明：逆操作的**正确性由作者负责**，
   运行库只保证「一定执行、按 LIFO、只执行一次」。漏掉一个线程，「卸载即归零」就失效。
3. `on_unload` 必须**幂等**，不得 panic、不得抛错、不得阻塞。它运行在组件卸载的逆操作栈里。
4. 依赖者先于提供者退场（论文 Theorem 70）：提供者卸载时先 `notify`，此时它的绑定仍在，
   你的组件在退场过程中仍能读到装载时的那份值。
5. 加载失败分两种：`on_load` 返回 `Err` 时还没有 handle，**组件必须在返回前自行释放**
   已分配的资源；若 `provided` 校验失败（越权或 schema 不符），桥接层会调用一次
   `on_unload(handle)`，再由核心 `drain()` 清掉所有已安装绑定。两种路径都不会留下
   半装载状态。
6. `retire()` 过的 fiber 永不复活：重新启用会创建**新 fiber** 和新 handle。

## 6. 能力与安全

- `inject` 声明即能力请求（§6.3）。`HostApi::get` 对未声明的键返回 `ExtError::Denied`，
  对声明但无提供者的键返回 `Missing`。组件拿不到 `Context`，因此无法绕过。
- `provides` 是能力授予：提供 manifest 未声明的键会被桥接层判为越权并让加载失败。
- `capabilities` 与 `external_effects` 供加载时审查。对外部系统的写操作属于 §6.1 的
  **emission**，运行库不追踪、不撤回。若组件需要恢复语义，必须自己声明并提供
  **补偿动作**（compensation），按 LIFO 参与卸载。
- **Every component in this build runs in-process with full trust**, whether it is a
  host-compiled factory or a native module opened by the P2 loader. A panic or UB in
  any of them can take the IDE down, and the language-level capability check does not
  stop malicious code (paper §6.3). A production open ecosystem needs the WASM runtime
  or a separate process; the bridge stays an ordinary fiber either way, it merely gains
  an execution boundary.

## 7. 依赖与组合

- 组件的 `injects` 直接成为核心的 `inject`，所以依赖图、激活顺序、级联退场、
  按提供者身份比较（`FiberId` 单调、值相同也算换人）全部由核心负责。
- 互依赖环会让相关组件永久 `Inactive`（§6.5）。运行时对依赖链深度设了上限 48，
  超过时记一条 `Notice` 而不是死锁。请在 manifest 里避免环。
- 多提供者共用一个 key 时，后安装者覆盖；卸载时会还原此前仍存活的绑定。
- 声明式配置由 `Loader::render` 协调，`Loader::hot_swap` 提供事务性热替换：
  新版本加载失败会回滚到运行中的旧配置，不会停在半替换状态（算法 10 的进程内版本）。

## 8. ABI and loaders

| | P1 in-process | P2 native (this build) | P2 WASM (not in this build) |
|---|---|---|---|
| Code form | `Extension` trait, factory registered at compile time | `cdylib` exporting `cairn_extension_v1` | WASM module with the same exports |
| Load | registry lookup by `entry` | `LoadLibraryExW` + `GetProcAddress` | wasmtime instantiate |
| Unload | `on_unload` | inverses, then `on_unload`, then `FreeLibrary` | drop instance |
| Contract | everything in this document | unchanged | unchanged |

`abi.rs` fixes `HostVtableV1`, `ExtensionExportsV1`, `ABI_VERSION = 1`, the entry
symbol `cairn_extension_v1` and the status codes. The native loader in
`crates/cairn-ext/src/native.rs` is their first real caller, which turned four
previously implicit rules into explicit ones:

- **Size query.** `get` and `on_load` are called with `out_cap == 0` first. The
  callee returns the number of bytes it needs and must write nothing and perform
  no observable side effect. The host then calls again with exactly that
  capacity; a second short buffer is an error, not a retry loop.
- **Borrowed inputs.** `manifest_ptr` and key pointers are valid for the
  duration of the call only, and are not NUL terminated. Copy what you keep.
- **Inverses before unload.** Every callback registered through `track` runs,
  newest first, before `on_unload`, and the library is unloaded only after
  `on_unload` returns — so a callback never points into unmapped memory.
- **No unwinding.** A panic must be caught inside the module. Unwinding across
  `extern "C"` is undefined behaviour; Rust aborts instead.

A working component lives in `crates/cairn-ext-sample`. Build it with
`cargo build -p cairn-ext-sample`, then place the resulting DLL next to a
manifest that names it:

```json
{
  "name": "acme.native",
  "version": "1.0.0",
  "module": "cairn_ext_sample.dll",
  "injects": [{"key": "cairn.host/cluster-snapshot@1", "schema": "cairn.host/cluster-snapshot.v1"}],
  "provides": [{"key": "acme.native/greeting@1", "schema": "acme.native/greeting.v1"}]
}
```

## 9. Layout

```
Cairn.exe
extensions/
  acme.hello.json          # P1: host-compiled factory named by `entry`
  acme.native/             # P2: one directory per dynamic component
    manifest.json          #     `module` names a file next to this manifest
    module.dll
```

Startup order: `extensions/` next to the executable, then `extensions/` in the
working directory. If neither has a manifest, the bundled examples are used so
a fresh checkout still shows the mechanism. Manifests are sorted by path; a bad
one is reported and skipped without affecting the rest.

`module` is a relative path inside the component's own directory. Absolute
paths, drive letters, `..` segments and symlinks that resolve outside the
directory are rejected at load time, before any code runs. The extension of the
file selects the loader: `.dll` native, `.wasm` rejected with an explicit error
in this build. A manifest sets either `module` or `entry`, never both.

Signature verification is **not implemented**. The loader opens whatever the
manifest names; there is no publisher identity and no allow list yet.

## 10. 不保证什么（必读）

1. **Dynamic loading is native-only.** A `.wasm` manifest is rejected with an
   explicit error; there is no wasmtime build here. WASM is the intended answer
   for cross-language components and for an actual execution boundary.
2. **No sandbox.** A native module runs in-process with the host's own trust
   (paper §6.3). The ABI decides what the host *hands over*; it cannot stop
   arbitrary machine code from opening a file or a socket. Real containment
   needs a process boundary, which does not exist yet. Do not describe the
   native loader as isolation.
3. **不验证逆操作正确性**（§5.1.1），也不撤回已经发出的外部副作用（§6.1）。
4. **不解决语义级接口兼容**（§6.6 明确列为开放问题），只做命名空间 + major + schema 检查。
5. **不提供第三方自定义 GPUI 界面**。P1 只能通过 `panels.renderer` 引用宿主已编译的
   通用渲染器（当前 `cairn.chat`），不能加载扩展自带的视图代码。要贡献全新的界面类型，
   需要 P2 的声明式视图协议或受控的 view factory 注册。
6. **不回收已驻留的 key 字符串**。见 §3。

## 11. 提交前检查清单

- [ ] `name` 点分小写；`version` 为 `x.y.z`
- [ ] 所有 key 符合 `<vendor.pkg>/<name>@<major>`，schema 以 `.v<major>` 结尾
- [ ] `provides` / `injects` 无交集、无重复
- [ ] `on_load` 只通过 `HostApi::get` 读声明过的键
- [ ] `provided` 里的每个键都在 manifest 中声明且 schema 一致
- [ ] `on_unload` 幂等、不 panic、释放全部资源
- [ ] `panels[].id` 唯一、`renderer` 是宿主已注册的通用渲染器
- [ ] 所有跨边界副作用都写进 `external_effects` 并给出补偿说明
- [ ] 用 `Loader::render` 的停用/启用、`hot_swap` 的失败回滚各验证一次
