# AGENTS.md — 本项目对 AI Agent 的强制约束

> **适用对象**：任何在本仓库中阅读、修改、生成、重构、调试或发布代码的 AI Agent
> （以及人类贡献者）。本文件是项目级规范，不是建议。
>
> **最高硬性约束**：必须遵守本项目所依据的论文
> *A Programming Paradigm for Spatiotemporal Composability*（论文原文不随仓库分发，见第 6 节）
> 的思想，**不得以任何理由违背其核心思想**。功能实现、修 bug、赶进度、简化代码、
> 复刻某个竞品的做法、临时绕过测试，都不构成违背的理由。
>
> **同样强制**：第 0 节的书面语言约定——仓库里的一切文字产物只用英文。

---

## 0. Language convention (mandatory, in force since 2026-12-02)

**Every written artefact in this repository is English only.** No Chinese in
anything committed, pushed, or published.

Applies to:

- **Commit messages** — subject, body and trailers. Conventional Commits
  (`feat:`, `fix(release):`, `docs:`, `release:` ...). Subject in imperative
  mood, no trailing period, 72 characters max. The body explains *why*, not
  *what*; the diff already shows the what.
- Annotated tag messages, release titles, release notes.
- Branch names, PR and issue titles/bodies, review comments.
- All documentation: `README.md`, `docs/*.md`, `AGENTS.md`, `CLAUDE.md`,
  `.cursorrules`, `.github/*.md`, `CHANGELOG`, and comments inside
  `installer/*.iss` and `scripts/*`.
- Code comments, doc comments, `//!` module docs, `TODO` / `FIXME` notes.
- Test names, fixture descriptions, example data — use placeholders such as
  `example-cluster` or `user@example.com`, never Chinese sample values.
- Log lines, error messages, and any string a developer reads.

Explicit exceptions — do not "correct" these:

- `README.zh-CN.md` is the translation of `README.md` and stays Chinese. It is
  a mirror, never the source: edit English first, then translate.
- End-user UI strings follow the product's own localisation plan and are not
  governed by this rule. If the UI is localised, the strings live in i18n
  resources; do not hardcode either language in view code.
- Quoted external material (a Chinese error message from a vendor tool, a user
  report) may appear verbatim inside a code block or quotation, with English
  explanation around it.

Legacy Chinese text is debt, not precedent:

- Never add a new Chinese paragraph, section, or file.
- When a document is substantially rewritten, convert the whole file to
  English in that same change.
- Do not run a mass translation sweep as a drive-by change — it buries the
  real edits in the diff.

A commit that violates this convention is rejected even when the code is
correct.

---

## 0.5 优先级与冲突处理

1. 优先级链（由高到低）：论文原文 → `crates/cairn-core/src/lib.rs` 模块文档 →
   `docs/ARCHITECTURE.md` → `docs/EXTENSIONS.md` → `README.md` → 现有代码。
   若发现代码与论文/文档冲突，**以论文和 `cairn-core` 的语义为准**，并把冲突如实报告。
2. 论文的核心思想是**承重墙**，不是可替换的实现细节。为接入某个功能而修改
   `cairn-core` 的语义（LIFO 撤回、提供者身份、上下文中介、声明式协调）一律禁止。
3. 若某条需求看起来确实无法在不违背论文的前提下实现：
   - **不得静默绕过，不得把折中方案描述成"已按论文实现"**；
   - 明确指出冲突的公理、给出符合论文的替代方案，并等待用户确认；
   - 若用户明确要求做例外，须在本文件「已知偏离」中登记，且限定影响范围。
4. 例外不能扩散：一处偏离不得成为下一处偏离的先例。

---

## 1. 五条不可违背的公理

### 1.1 上下文中介（§3.3，context paradigm）

所有对共享环境的改动、以及组件之间的全部交互，**只能经由 `Context` 中介**。
运行库必须看得见状态与依赖的全貌，否则时间/空间可组合性的元理论不再成立。

- 新增的运行期实体（连接、轮询、订阅、面板、缓存、注册项）必须是一个
  `Component` 的实例（fiber），由 `Loader::render` 协调，而不是散落在全局的裸资源。
- 禁止新增 `static mut` / 可变全局单例 / 不受 fiber 生命周期约束的后台线程来共享状态。
- 进程内组件之间不得靠直接持有对方引用、传回调、硬编码调用顺序来形成隐式依赖。

### 1.2 装载即留痕，卸载即归零（§3.1，可回滚效应）

每一次装载对上下文做的变换，**必须同时登记逆操作**；逆操作由运行库持有，
按扭结复合以 **LIFO** 执行，且幂等（最多生效一次）。卸载后环境必须回到装载前。

- 必须写成 `ctx.effect(|scope| { ...; scope.on_dispose(...) })`，不能用散落在调用方的
  `cleanup()` / `deactivate()` 代替。
- `set` 自带 withdraw 与旧绑定还原；额外副作用（线程、连接、注册、文件句柄、
  `FreeLibrary` / WASM instance drop）必须显式登记 `on_dispose`。
- 已停用（retired）的 fiber 永不复活；重新启用应产生一个全新的 `FiberId`。
- **正确性由组件作者负责**：逆操作必须真的撤干净，运行库只保证「一定执行、
  一定按 LIFO、一定只执行一次」。不得把"运行时看起来没报错"当作证据。

### 1.3 依赖是声明式、响应式、按提供者身份（§3.2，reactive coeffects）

- 依赖只能通过 `.inject([...])` 声明，不能运行期手工查找、不能靠启动顺序保证。
- 变化按声明分类为激活 / 失活 / 中性；中性变化不得引起任何动作。
- 重连依据是**提供者身份**（`FiberId` 单调递增、永不复用），不是值相等。
- 退场顺序不可颠倒：先标记 `Unloading` 并通知依赖者，依赖者完成退场后
  才执行提供者的逆操作，使依赖者仍能读到当初装载时的绑定（Theorem 70）。
- 禁止依赖环（§6.5 会永久 inactive）。

### 1.4 组件平权，不给任何功能开特权通道（§5.3、§6.3）

- 新功能优先做成**普通组件**，与 `kube:cluster`、`kube:catalog`、`ui:pane` 平权；
  宿主不设固定扩展点，第三方组件不享有特殊 API。
- 宿主自身能力（如 `cairn.host/cluster-snapshot@1`）也必须由普通组件发布，
  走与第三方相同的 schema 化值协议。
- `inject` 就是 capability request：加载时审查，未声明的键不得读取。
- key 必须带命名空间与版本（`<vendor.pkg>/<name>@<major>`），跨边界只传
  **schema + 字节**，禁止传 Rust 类型 / `dyn Any` / `TypeId`（`docs/EXTENSIONS.md`）。

### 1.5 声明式协调与事务性（§5.2、算法 10）

- `Entry` 是唯一事实来源；`Loader::render` 按 `id` + `fingerprint` 只动变化节点，
  保留未变化节点，**子先于父**。
- 切换开关 / 换配置只能**原地修改现有 `Entry` 的 `config` 或 `disabled`**。
  重建整个配置列表会生成新的 `Component` 身份，导致所有组件被误判为新组件而全部重启——
  直接破坏「只动变化节点」的承诺。
- 热替换必须事务性：失败回滚到旧配置，绝不停在半装载 / 半替换状态。

---

## 2. 边界必须诚实（§6.1，emission）

论文明确划了系统边界：已写出去的字节、已发出的请求属于 emission，作用是 `idΓ`，
**不追踪、不回滚**，只能靠 withhold 或 compensation 逼近。

- 对真实集群的 `DELETE` / `merge-patch` / `/scale` 等写操作，不得声称"可撤销"，
  不得伪造回滚 UI。
- 不得用 mock / 合成数据冒充真实实现（`DEMO` 与 `LIVE` 必须在界面上明确区分）；
  找不到 `kubectl`、没有 metrics-server、连接失败时，必须如实报错，而不是假装成功。
- 进程退出等于全部卸载；本项目无持久化，不要把临时状态说成持久能力。

---

## 3. 明确的反模式（见到即视为违规）

| 反模式 | 为什么违规 |
|---|---|
| 为了"简单"把新功能写成全局函数 + 全局状态，不建 Component | 绕过上下文中介，运行库看不见 |
| 起一个后台线程/定时器却不提供能被 `on_dispose` 停掉的句柄 | 卸载后环境不归零 |
| 手写分散的 `cleanup` / `deactivate` 钩子替代 `ctx.effect` | 逆操作不由运行库持有，无法保证 LIFO 与幂等 |
| 组件里 `Rc::clone` 别的组件、直接调对方方法 | 隐式依赖，`notify` 无法级联 |
| 为第三方/扩展功能在 `views::create` 里开硬编码特权渲染通道，绕过组件与值协议 | 制造宿主固定扩展点（论文 §1.2.1 批评的对象）；内置 `TabKind` 分派不在此列 |
| 启用/停用时重建 `configured_entries()` | 组件 identity 变化 → 全量重启 |
| 跨扩展边界传 `Arc<dyn Any>`、`TypeId`、具体 Rust 类型 | 破坏 ABI 稳定性与语言独立性（§6.4/§6.6） |
| 改 `cairn-core` 的撤回/通知语义来迁就上层需求 | 直接违背承重墙 |
| 让 `cairn-core` 依赖 GPUI / 让 `cairn-ui` 认识 Kubernetes | 破坏单向分层 |
| 引入依赖环、无版本 key、加载时不审查能力 | §6.5 / §6.6 / §6.3 |

---

## 4. 每次改动的自检清单

提交或向用户报告"完成"之前，逐条核对：

1. **新增了运行期实体吗？** → 它是 Component/fiber 吗？`inject` 声明了吗？
   它的逆操作具体在哪一行 `on_dispose`？
2. **停用它在 Composition 面板里会怎样？** → 所有依赖者是否同时退场（`pending`/`inactive`
   而非报错）？重新启用是否产生新 fiber？进程是否从未重启？
3. **有没有残留？** → 线程、订阅、绑定、注册项、全局状态是否全部撤回？
   失败路径（加载中途出错）是否也无残留？
4. **有没有重建整个 Entry 列表？** → 确认只是原地改 `config` / `disabled`。
5. **涉及扩展吗？** → manifest 校验、key/schema 版本、能力声明、值协议、
   `hot_swap` 回滚是否都覆盖（`docs/EXTENSIONS.md` §11「提交前检查清单」的 9 项）。
6. **边界说清楚了吗？** → 不可撤回的 emission、mock/demo 数据、未实现的能力，
   是否在文档和回复里如实标注，而不是模糊带过。
7. **测试**：`cargo test --workspace --release`（本机 dev profile 首次编译会卡死在
   `windows-registry`，本项目验证一律走 `--release -j 4`）。新增机制须补组合性测试，
   而非只测 happy path。
8. **Language**：每个新写或改动的词都是英文吗——commit message、文档、注释、
   release notes、测试名？中文只允许留在 `README.zh-CN.md` 和被引用的外部原文里。
   （第 0 节）

---

## 5. 已知偏离（诚实登记，不得扩散）

- `crates/cairn-kube/src/api.rs` 的动态 CRD 注册表是**进程全局**的，不是上下文绑定。
  这是现有代码的历史事实，测试必须放在独立二进制或合并测试以避免并行互相清空。
  新代码不得新增此类全局可变状态；改动此模块时须评估迁移到上下文绑定的方案。
- Third-party components come in three shapes: in-process factories, native `cdylib`
  modules (`crates/cairn-ext/src/native.rs`) and WebAssembly modules
  (`crates/cairn-ext/src/wasm.rs`). The manifest, value protocol and lifecycle contract
  are identical across all three — a loader change that would require altering them is a
  design error, not a shortcut.
  - Only the **WASM** loader is a boundary: no WASI, two capability-checked imports, a
    fresh instance per activation, 64 MiB of linear memory, and an instruction budget per
    host→guest call. Do not weaken any of those budgets to make a component "just work";
    a component that cannot fit is a component that needs a different shape.
  - The **native** loader is **still in-process and fully trusted**. Do not describe it as
    a sandbox, and do not let the existence of the WASM loader imply it is one.
  - Authenticity is a third, separate property (`crates/cairn-ext/src/trust.rs`). A `.dll`
    needs an Authenticode chain the OS trusts or a pinned SHA-256; a `.wasm` can only be
    pinned, since WebAssembly has no OS-level signature. `extensions/trust.json` is
    per-directory policy, and no file means strict. Do not weaken the default to
    `allow_unsigned` because a component "just needs to work" — the exception is the
    user's decision to record, and the panel must keep showing it afterwards.
  - Never check a signature after the code is loaded. `WinVerifyTrust` runs before
    `LoadLibraryExW`; a check that happens later is a log line, not a gate.
  - `.wasm` used to be rejected with an explicit error and that error was the honest
    answer at the time; it is not a precedent for rejecting a format silently.
- Third-party UI is data. A panel either names a host renderer (`cairn.chat`) or a `view`
  key carrying a `cairn.view/panel.v1` tree, which the host interprets
  (`crates/cairn-app/src/views/declarative.rs`). There is no view-factory registration and
  no path that loads third-party view code — that would make the host a plugin runtime
  instead of a renderer of schemas.
  - Nodes carry semantic tokens (`tone`, `gap`), never pixels, colours, or markup. Adding
    a node type or renaming a tag is a schema-major change; renaming silently breaks every
    component already published.
  - The tree is untrusted input: `cairn_ext::view::parse` bounds depth, node count and text
    length, and the renderer walks only a validated tree. Do not raise those limits to make
    one panel "work".
  - No event handlers exist. A panel is a function of what is bound in the context; making
    it interactive needs a reverse channel with its own capability story, which is not in
    this build. Do not fake it by polling host state from the renderer.
- `Loader::hot_swap` 目前只有 `cairn-core/tests/composability.rs` 与 `cairn-ext` 测试调用，
  尚未接入 UI 入口。
- AI 助手（`cairn-ai`）是**第一方 P1 组件**：它有自己的 manifest、走 `Loader::render`、
  停用即撤回，但代码编进宿主，并通过具体的 `cairn.ai/session` 绑定与宿主面板通信。
  这不符合「跨边界只传 schema + 字节」的第三方规则，也不能被第三方复用为自定义 UI 通道；
  第三方 AI 面板需要 P2 的声明式视图协议。不得以此为理由给其他功能开同类捷径。
- DSH 通过受管子进程运行，`on_dispose` 会 kill + join；它不是沙箱，只是进程隔离。
  不得把「子进程」描述成安全边界。
- AI API key 只能存 Windows Credential Manager（`CredWriteW`，DPAPI 保护）。不得写入
  `AiConfig`、配置文件、日志、manifest 或测试数据；启动 DSH 时读取一次并经 stdin 交给
  子进程。UI 的 `secure` 输入框与 `Forget stored key` 是这条约束的实现。
- AI 的 Python 与 DSH SDK 运行时**随发行包分发**（`runtime/python`），激活组件不联网
  安装依赖；`runtime/` 缺失属于打包缺陷，必须报错并提示重装 Cairn，不得退回到运行期下载。
  卸载 AI 组件只杀 DSH 进程、撤回绑定，不删除发行包内的 `runtime/`。

---

## 6. 权威资料位置

| 内容 | 路径 |
|---|---|
| 论文原文 | `A Programming Paradigm for Spatiotemporal Composability.pdf`（仅本地副本，未纳入仓库） |
| 理论与运行库对照表 | `crates/cairn-core/src/lib.rs` 模块文档 |
| 机制、链路、理论边界 | `docs/ARCHITECTURE.md` |
| 第三方组件接入规范 | `docs/EXTENSIONS.md` |
| 产品说明与边界 | `README.md` |
| 可回滚效应 / 响应式余效应 / 装载器 | `crates/cairn-core/src/{effect,context,fiber,runtime,loader}.rs` |

**一句话记住**：万物皆组件；装载即留痕，卸载即归零，依赖随上下文自动重连。
