# Cairn

[English](README.md) | **简体中文**

**一个 Kubernetes IDE。** 用 Rust + [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) 写成，
界面组件来自 [GPUI Kit](https://github.com/longbridge/gpui-kit)，
而它的架构直接实现了一篇论文：《A Programming Paradigm for Spatiotemporal Composability》。

Cairn 不只是"又一个 k9s 界面"。它把论文里的两个机制当成产品的承重墙：

- **可回滚效应（revertible effects）** —— 每一个打开的面板、每一条 watch、每一次订阅，
  都是登记在上下文里的一次效应，携带自己的逆操作。关掉面板时没有"清理代码"要写，
  也没有残留：运行库按 LIFO 把这次打开所做的一切原样撤回。
- **响应式余效应（reactive coeffects）** —— 每个面板静态声明它需要什么（`cluster`、`catalog`），
  运行库据此决定它何时激活、何时退场。把集群组件停掉，所有面板会在同一瞬间失去依赖并退场；
  再打开，它们自己回来。进程没有重启过。

这不是比喻。`crates/cairn-core` 就是论文 §3–§5 的运行库实现，`crates/cairn-app` 是它的第一个
真实应用。

> **贡献者与 AI Agent 必读**：本项目的所有改动都必须遵守该论文的核心思想，
> 不得以任何理由违背。完整约束（五条公理、反模式、自检清单、已知偏离）见
> [AGENTS.md](AGENTS.md)。

---

## 界面

![总览](docs/screens/overview.png)

左侧是导航轨（Cluster / Workloads / Config / Network / Storage / Access / Extend），
中间是资源表，右侧是详情抽屉，底部状态栏实时显示 fiber 数量——你能亲眼看到每个面板都是一个 fiber。

- **总览**：节点健康、Pod 运行/失败数、Deployment 可用性、CPU/内存水位、最近事件。
- **资源表**：任意资源类型的列、排序、过滤、命名空间筛选、虚拟化滚动（上万行不卡）。
  工具栏的 Columns 菜单可以逐列显隐（名称列固定），选择按类型记住并跨重启保留，
  窗口变窄时仍按可用宽度自动少显示几列。
- **详情抽屉**：Metadata / Labels / Containers / Conditions / Rollout / Routing，YAML 高亮与
  **编辑后 Apply**（LIVE 走 `PUT`，DEMO 改本地快照），对象事件；
  Pod 的每个容器有独立卡片：状态/重启/镜像/端口/挂载/探针、requests/limits、CPU/内存实时值与 sparkline；
  Node 显示地址、系统信息、taints、capacity/allocatable、conditions、CPU/内存/Pods 用量与该节点 Pod 列表。
  Workload 之外的常用类型也有专门视图：Job/CronJob 的完成数与调度、Service 的 selector 与匹配 Pod、
  Ingress 的规则与 TLS、RBAC 的 rules/subjects、ConfigMap 的键值、Secret 的键（默认掩码，可在本地解码查看）、
  PVC/PV 的容量与绑定、HPA 的目标与当前值。CronJob 可一键 Suspend / Resume（LIVE 走 `PATCH`），
  也可以 Run now 立刻起一个 Job；Job 可以 Rerun（都是新建对象，因为 Job 的 pod template 不可变）。
  Deployment 的 Rollback 从它自己的 ReplicaSet 历史里挑上一个 revision——
  和 `kubectl rollout undo` 一样整份替换 template（LIVE 走 `PUT`），没有历史时按钮不出现。
- **日志面板**：LIVE 通过 `pods/log` 拉取真实容器日志（1 秒 tail 轮询）、容器选择、Previous、
  错误提示；DEMO 使用合成流。级别着色、文本过滤、跟随/暂停、行数统计。
- **Create 资源**：`Ctrl+K → New resource`，YAML 模板 + 编辑器提交；LIVE 走 `POST` 到 API server，
  DEMO 只改内存快照，界面写明「POST 是不可撤回的 emission」。
- **端口转发**：`Ctrl+K → Port forwards`，每条转发是一个 `cairn.net/port-forward@1` 组件 fiber，
  注入 `cluster`、由 `ctx.effect` 的 `on_dispose` 结束 `kubectl port-forward` 子进程；
  停止 / 关闭面板 / 停用集群都走同一个 `fiber.retire()`，DEMO 明确禁用。
- **Helm**：直接从集群的 Secret 读 release（`helm.sh/release.v1`，gzip+base64），
  同名 release 只显示最新 revision，状态着色；另有完整 revision 历史，并可通过本机 `helm` CLI
  执行 install / upgrade / rollback / uninstall（仅 LIVE、Uninstall 二次确认、写明不可撤回）。
- **Exec**：在 Pod 里执行命令。真实集群走 `kubectl exec`；没有集群时是模拟 shell。
- **Catalog**：集群服务的全部资源类型，按类别分组，带对象计数——包括 API discovery 发现的 CRD。
- **Composition**：运行时的 fiber 检查器——每个 fiber 的状态、声明的余效应、解析到的提供者、
  安装的绑定、以及一条事件流。这里可以一键停用/启用集群组件，观察整个界面如何响应。
- **命令面板**：`Ctrl+K`，输入即搜——命令、资源类型，以及集群里真实对象的名字、命名空间、
  标签（`svc`/`deploy`/`cm` 这类别名同样识别）。回车直接打开对象详情，`↑`/`↓` 选择。
  打开多个会话时，搜索覆盖**所有**会话的 store，命中行标出所属会话；选中会先切到那个会话
  再打开抽屉，同分时当前会话优先。
- **多集群热栏**：每个集群会话是一个独立的根上下文——自己的 fiber、watch、标签页、详情抽屉
  与 AI 会话。顶栏下方的热栏一键切换，切换不重连、不丢状态；`+` 从 kubeconfig context 或
  模拟集群新开一个会话，`×` 关闭时按 LIFO 卸载该会话的全部效应。
- **主题**：深色/浅色。
- **可折叠侧栏**：`Ctrl+B`，窄屏时把空间还给表格。

| | |
|---|---|
| ![资源表](docs/screens/pods.png) | ![详情抽屉](docs/screens/detail.png) |
| 资源表：列自适应窗口宽度，行虚拟化 | 详情抽屉：元数据、YAML、事件，带操作 |
| ![组合检查器](docs/screens/composition.png) | ![Catalog](docs/screens/catalog.png) |
| 组合检查器：每个面板都是一个 fiber | Catalog：集群服务的全部资源类型 |
| ![Helm](docs/screens/helm.png) | ![Exec](docs/screens/exec.png) |
| Helm：读 release Secret，LIVE 可写 | Exec：kubectl 后端，或内置模拟 shell |
| ![列显示定制](docs/screens/columns.png) | ![Deployment 回滚](docs/screens/rollback.png) |
| 列菜单：逐列显隐，按类型记住 | Deployment：从 ReplicaSet 历史回滚 |

## 安装

### Windows 安装包（推荐）

从 [Releases](https://github.com/youjia0721/cairn/releases/latest) 下载
**`Cairn-0.1.1-windows-x64-setup.exe`** 并运行。

- 按用户安装到 `%LOCALAPPDATA%\Programs\Cairn`：不需要管理员权限，不弹 UAC。
- 创建开始菜单快捷方式（桌面快捷方式可选），在「应用和功能」里登记卸载项，安装完成可直接启动。
- 安装后约 216 MB，大部分是 AI 助手自带的 CPython 运行时。

要求：**Windows 10 / 11 x64**。启动本身不要求 Rust、Python、kubectl 或 helm——AI 面板自带
Python；只有 exec、端口转发和 Helm 写操作才调用本机 `kubectl` / `helm`，缺失时如实报错。

### 便携版

解压 `Cairn-0.1.1-windows-x64-portable.zip`，运行 `Cairn.exe`。`runtime/` 与 `extensions/`
必须和 exe 放在同一目录：它们按可执行文件位置解析，不是按工作目录。

### 从源码

```bash
git clone https://github.com/youjia0721/cairn.git && cd cairn
./scripts/run.sh
```

启动时默认连接 kubeconfig 的 `current-context`，与 `kubectl` 一致。机器上完全没有 context 时
以**未连接**状态启动并说明原因——不会凭空造一个集群。想在没有集群时体验界面，需要显式要求
模拟集群：

```bash
CAIRN_CONNECT=demo ./dist/Cairn.exe
```

> **只有一个可执行文件，没有「演示版 / 正式版」之分。** 顶栏的集群胶囊会明确标出 `DEMO` 或
> `LIVE`。点开它就能在这台机器的 kubeconfig context 之间一步切换；切过去之后，所有面板读的都是
> 真实 HTTP 请求的结果；连不上会明确报错，不会假装连上。见
> [连接真实集群](#连接真实集群) 与 [本地验证真实链路](#本地验证真实链路)。

### 构建环境（本机）

这台机器上没有 MSVC 链接器，因此构建走 `x86_64-pc-windows-gnu`：

- `rust-toolchain.toml` 指定工具链；
- `.cargo/config.toml` 把链接器指向 `D:\toolchain\mingw64\bin\x86_64-w64-mingw32-gcc.exe`；
- `scripts/build.sh` 会把 MinGW 的 `bin` 前置到 `PATH`（gcc 需要它自己的 `ld.exe`）；
- `crates/cairn-app/build.rs` 用同一套 MinGW 的 `windres` 把图标与版本信息编进 exe；找不到
  `windres` 时构建照常成功，只是没有图标（可用 `WINDRES` 显式指定路径）。

在装有 Visual Studio Build Tools 的机器上，删掉 `.cargo/config.toml` 的 `[target...]` 段、
把 `rust-toolchain.toml` 的 channel 改成 `stable` 即可。

GPUI 在关闭 `debug_assertions` 时**在构建期**预编译 HLSL，这也是唯一可以发出去的形态：开着
debug 断言时它改为在**启动时**从 `$CARGO_MANIFEST_DIR/src/shaders.hlsl` 编译——那是构建机
cargo 缓存里的路径，于是产物只在构建它的那台机器上能开窗，换一台就报
`Creating DirectX renderer`。所以 release 构建需要 Windows SDK 的 `fxc.exe`：
`scripts/build-release.ps1` 会先找（`PATH`、`D:\toolchain\fxc`、Kits 目录），找不到就直接停下并
说明原因。产物是一个 34 MB 的 `target/release/cairn-app.exe`（`dist/Cairn.exe` 就是它），运行时
不依赖 SDK、不依赖 cargo 缓存、也不依赖着色器源文件。

### 窗口打不开时

`cairn: failed to open window: …`（最常见的是结尾 `Creating DirectX renderer`）表示 GPU 层没
起来。Cairn 通过 Direct3D 11 绘制，需要支持它的显示驱动——虚拟机、远程桌面会话、只有
Microsoft Basic Display Adapter 的机器都会在这一步失败。

```bash
Cairn.exe --diagnose
```

不打开窗口就能打印渲染相关事实：会话类型、屏幕尺寸、`d3d11.dll` / `dxgi.dll` / `dcomp.dll`
能否加载、着色器是不是构建期就嵌进了二进制。同一份信息连同完整的错误链会追加写入
`%APPDATA%\cairn\startup.log`，失败对话框里会写明这个路径。在驱动本身正常的机器上，可以用
`GPUI_DISABLE_DIRECT_COMPOSITION=1` 排除 DirectComposition 这一项。

如果你装了 VS Build Tools + Windows SDK，想回到标准路径：删掉 `[profile.release]` 里的
`debug-assertions`/`overflow-checks` 两行即可，其余不用动。

### 连接真实集群

`cairn-kube` 现在带一个真正的 API 客户端（`client.rs` / `live.rs`）：

- 读同一份 kubeconfig，认证方式与 `kubectl` 对齐：客户端证书（内联或文件，相对路径按
  kubeconfig 所在目录解析）、bearer token（内联或 `tokenFile`）、basic auth、
  `auth-provider` 里存着的 token，以及 **`exec` 凭据插件**——`aws eks get-token`、
  `gke-gcloud-auth-plugin`、`kubelogin`、`oidc-login` 等按厂商的方式真实执行，token
  过期时自动重新获取；
- 按 `api/v1` 与 `apis/<group>/<version>` 的路径列取 22 种资源；
- 每 3 秒做一次全量快照（列取 → 替换该类型的本地快照），连不上时退避到 6 秒并把错误
  一路显示到状态栏、集群胶囊和设置页；
- 连接不再阻塞窗口：凭据解析、discovery 与首次快照都在工作线程上，数据到达前面板显示
  「连接中」；被拒绝的请求会写明用的是哪种凭据——`credentials: bearer token · the
  kubeconfig token may have expired`——而不是一个孤零零的 `401`；
- 读不全的 kubeconfig 仍会列出它的 context：能解析的部分保留，设置页给出文件名与**具体
  哪个字段**失败——因为「检测到 0 个 context」和「这台机器没有 kubeconfig」看起来一样。

在顶栏点开**集群胶囊** → 直接选一个 context 即可连接；或 Settings → Cluster → **Connect**。
启动时默认连接 kubeconfig 的 `current-context`（与 `kubectl` 一致）。机器上完全没有
context 时**不会**加载模拟集群：应用以「未连接」状态启动，总览页说明原因，顶栏胶囊显示
`disconnected`。`CAIRN_CONNECT` 用于覆盖这个默认行为：

```bash
CAIRN_CONNECT=<context-name> ./dist/Cairn.exe   # 指定 context
CAIRN_CONNECT=auto ./dist/Cairn.exe             # 用 kubeconfig 的 current-context
CAIRN_CONNECT=demo ./dist/Cairn.exe             # 显式使用内置模拟集群
```

Windows PowerShell：

```powershell
$env:KUBECONFIG = "C:\path\to\config"; $env:CAIRN_CONNECT = "auto"; .\dist\Cairn.exe
```

`auto` / `current` 会读 kubeconfig 的 `current-context`（读不到时退回第一个 context）。
指定了不存在的 context 时会提示并停在未连接状态，不会静默假装成功；也没有任何 context 时
同样是未连接状态。模拟集群只能显式进入：`CAIRN_CONNECT=demo`，或在顶栏集群菜单里选
`cairn-demo`（`scripts/live-demo.py` 与截图脚本走的就是这条显式路径）。`KUBECONFIG`
环境变量同样生效，
可以指定一份独立的 kubeconfig，不必改动 `~/.kube/config`。

**API discovery**：连接后会走一遍 `/api`、`/api/v1`、`/apis` 和每个组的 preferredVersion，
把集群实际服务的类型注册进来；自定义资源因此会出现在 Catalog 里、能被列表和同步。
类型名在运行时 interning 成 `&'static str`（CRD 数量有界，泄漏是划算的）。

**指标**：CPU 与内存来自 metrics-server（`/apis/metrics.k8s.io/v1beta1`），
按 Kubernetes 自己的量纲解析（`123456789n` 纳核、`150m` 毫核、`512Mi`）。数字折回对象上
（`metrics.cpu_millis` / `metrics.memory_mib`），所以表格、节点进度条和总览看的是同一份；
总览的 CPU/内存卡片各带一条最近 60 个采样（约 3 分钟）的柱状曲线。没装 metrics-server 时
卡片直接写"no metrics-server"，而不是画一条平线冒充 0 负载。

**写操作**：详情抽屉里的 Delete / Scale / Restart 在真实集群上会真的发请求——
DELETE、`/scale` 子资源的 merge-patch、以及给 Pod 模板打 `restartedAt` 注解；
删除需要点两次（第一次是"确认"）。没有集群时改的是本地快照。

限制：用轮询而不是 watch（一次 list 只发一个请求、语义确定，不会像卡住的 watch 那样静默失效）；
不支持 `insecure-skip-tls-verify`（会明确报错，要求给 CA）；exec 依赖本机的 `kubectl`
（找不到时会说明，而不是假装有终端）。

### 本地验证真实链路

没有真实集群也想看正式模式，可以起一个本地 API 端点。它**不是** Kubernetes 集群，但 Cairn
走的是与生产集群完全相同的代码路径——kubeconfig 解析、`ureq`/`rustls`、`/api` discovery、
22 种资源的全量快照、metrics-server、DELETE / merge-patch——唯一的区别是谁在回答 HTTP 请求。

```bash
# 双击 dist/Cairn-live.bat，或在项目根目录：
python scripts/live-demo.py --launch dist/Cairn.exe
```

脚本会：

- 在 `127.0.0.1:16443` 起一个标准 Kubernetes JSON API（含 CRD、Helm Secret、metrics-server 响应）；
- 生成一份独立的 kubeconfig 到 `dist/.cairn-live/`，**不改**你自己的 `~/.kube/config`；
- 用 `KUBECONFIG` + `CAIRN_CONNECT=cairn-live` 启动 Cairn，顶栏显示 `LIVE`；
- 在控制台打印每一个来自 Cairn 的 HTTP 请求，包括详情抽屉里 Delete / Scale / Restart
  发出的 DELETE 与 PATCH。

CPU/内存采样按正弦漂移，另有一个 Pod 每 15 秒改变 phase——3 秒轮询会把服务端的变化带回
界面，可以直接看到曲线和数据在动。`python scripts/live-demo.py --self-test` 会自检全部
38 个端点，以及 PATCH / POST / PUT 写操作（POST 创建、PUT 替换会把 manifest 留在服务端
状态里，下一轮同步就能看到）。验证环境的边界同样如实说明：LIVE 日志走真实的 `pods/log`
HTTP 路径，但 live-demo 服务器提供的是合成日志行；Exec 与端口转发依赖本机 `kubectl`、
Helm 写操作依赖本机 `helm`，缺失时界面如实报错；live-demo 没有 SPDY 端点，
所以端口转发只能对真实集群验证。

![正式模式：LIVE 标识、来自 /version 的版本号、来自 metrics-server 的 CPU/内存曲线](docs/screens/live-mode.png)

### 高分屏与窗口自适应

GPUI 的 `viewport_size()` 已经是**逻辑像素**，显示缩放由框架在布局与绘制时统一处理。
工作台根容器用 `size_full()` 填满父容器，顶栏、导航、内容区和状态栏用 flex 分配剩余空间，
所以改变窗口大小、点最大化、跨不同 DPI 的显示器时，界面都会由布局引擎自动重排，
不需要（也不能）再按 `scale_factor` 手工换算。表格列数按逻辑视口宽度决定：
窄窗口少显示几列，宽窗口多显示几列，不会把列裁在半截。

早期版本曾在 `render` 里按 `viewport / scale_factor` 固定根容器宽高，在 125% 缩放下
把整个工作台缩到窗口的 80%（右下留白），并且窗口尺寸变化后不会重排；该补偿及其开关
`CAIRN_NOFIT` 已移除。

![最大化窗口：内容铺满整块屏幕，表格按可用宽度排满 9 列](docs/screens/window-adaptive.png)

窄窗口会自动减少列数而不是把列裁在半截（下图 8 列）；`scripts/shot.ps1 -DpiAware` 可让
截图按物理像素抓取整个窗口——不加这个开关时，未声明 DPI 感知的进程只会看到 1/1.25 的
窗口，反而会掩盖留白问题。

### 测试

```bash
cargo test -p cairn-core
```

12 个测试，直接对应论文的定理：

| 测试 | 断言的东西 |
|---|---|
| `effects_revert_in_lifo_order` | 逆操作按 LIFO 执行（扭结复合） |
| `temporal_composability_recovers_the_context` | 卸载后上下文回到装载前的状态 |
| `dependents_tear_down_before_their_provider_and_still_read_it` | 依赖者先于提供者退场，且退场时仍能读到依赖（Theorem 70） |
| `replacing_a_provider_reactivates_dependents` | 提供者被替换（值相同、身份不同）时依赖者重新激活 |
| `the_last_provider_restores_the_previous_binding` | 撤销覆盖式提供时恢复被覆盖的绑定 |
| `isolation_gives_two_contexts_independent_bindings` | 隔离域互不干扰 |
| `a_failing_component_leaves_nothing_behind` | 装载失败时部分安装被回滚 |
| `a_dependent_waits_for_its_provider_instead_of_failing` | 依赖未满足时等待而非失败 |
| `reconciliation_quiesces_where_a_fresh_load_would` | 增量协调的终态等于全新装载（Theorem 80） |
| `hot_swap_rolls_back_a_failed_reload` | 热替换失败时回滚到旧配置 |
| `unloading_everything_leaves_no_residue` | 全量卸载后没有残留 fiber 或绑定 |
| `parent_unload_cascades_to_children` | 父组件卸载级联到子组件 |

`crates/cairn-kube` 另有 28 个测试，都跑在真实数据上：

- `tests/live.rs`（6 个）：起一个本地 `std::net` HTTP 服务器按真实 API 的路径回应，
  验证列取解析、整轮同步替换陈旧对象、CRD 发现、404 上报为错误、空 server 视为配置错误，
  以及指标只折到真实存在的对象上（不会为不存在的对象凭空造一条）。
- `tests/discovery.rs`（2 个）：动态类型注册后能得到正确路径；清空后内置类型仍在；
  同一个名字 interning 只分配一次。
- 单元测试（20 个）：Helm release 的 Secret 往返、普通 Secret 不误判、多 revision 只留最新、
  损坏 payload 被跳过、kubeconfig 解析与 `current-context` 读取，以及 metrics 的量纲解析
  （纳核/毫核/整数核、Ki/Mi/Gi/字节）、NodeMetricsList 与 PodMetricsList 的解析
  （Pod 总量 + 每容器明细，写回 `metrics.containers`）；另有 rollout 历史选择（只认
  ownerReference、取当前 revision 之下最新一个、单 revision 时无目标）、rollback 的整份
  template 替换，以及 Job 重跑/CronJob 手跑生成的清单（去掉旧 controller-uid 与 selector）；
  还有一条直接跑在模拟集群上的断言：演示数据的 Deployment 真的能找回上一条 revision。

`crates/cairn-ext` 另有 17 个测试，验证第三方组件边界：key 命名与 schema/major 校验、
manifest 拒绝自依赖、panel 声明校验、值协议往返（10 个单测），以及跨厂商组件经由
namespaced key 组合、停用提供者后依赖者级联退场并执行 `on_unload`、重新启用创建新
fiber、加载失败无绑定残留、能力拦截与 schema 漂移、`hot_swap` 失败回滚（7 个组合性测试）。

`crates/cairn-ai` 另有 11 个测试：动作围栏解析与白名单、Secret 脱敏、prompt 截断、
DSH 事件协议、echo 子进程真实往返（含 delta）、Windows Credential Manager 往返、
自带运行时发现，以及组件经 `Loader::render` 装载/撤回/重新装载。
`cairn-app` 另有 15 个测试：`@` 词法（只在该词边界打开、附加时只移除 mention token）、
命令面板匹配打分、会话标题去重，以及列偏好的读写往返与坏文件降级。
**全项目合计 83 个测试**，全部通过。

## 架构

```
crates/
  cairn-core/     论文的实现：上下文、效应、余效应、fiber 状态机、声明式装载器
  cairn-kube/     Kubernetes 领域层：对象模型、store、模拟集群、kubeconfig
  cairn-ext/      第三方组件边界：manifest、key 命名空间、值协议、HostBridge
  cairn-ai/       BYOK AI 组件：DSH SDK 子进程、聊天状态、动作提议
  cairn-ui/       主题与控件库（表格、标签页、代码视图、日志视图、文本框）
  cairn-app/      IDE 本体：工作台、导航、面板、检查器
```

依赖方向是单向的：`cairn-app → cairn-ui → (无)`、`cairn-app → cairn-kube → cairn-core`、
`cairn-app → cairn-ext → cairn-core`、`cairn-app → cairn-ai → cairn-ext`。
`cairn-core` 不依赖 GPUI，`cairn-ui` 不认识 Kubernetes，`cairn-ai` 不认识 GPUI。

细节见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 第三方组件

Cairn 允许外部开发者按 [docs/EXTENSIONS.md](docs/EXTENSIONS.md) 接入组件，**不需要改动
`cairn-core` 的任何语义**：桥接层把 manifest 翻译成普通的 `Component`，运行时就是一个
普通 fiber，和 `kube:cluster` 平权——同样声明 `inject`、同样用 `ctx.set` 安装绑定、
同样在 `retire()` 时按 LIFO 撤回。宿主不提供特权扩展点，只提供领域词汇。

- 一个组件 = 一个 JSON manifest + 实现 `Extension` 的代码（`on_load` / `on_unload`）。
- key 形如 `vendor.package/name@major`，值是 `schema + JSON`，避免跨边界传 Rust 类型。
- `inject` 即能力请求：未声明的读取在加载时就被拒绝。
- 配置树由 `Loader::render` 协调，单个组件的启用/停用只翻转该 `Entry` 的 `disabled`
  标志，不会重建无关组件。

`extensions/` 下有两个示例 manifest（`dist/extensions/` 里有同样一份，随 exe 分发）。
侧栏 **Extend → Extensions** 可以查看并启用/停用；停掉 `acme.hello` 后，依赖它的
`acme.report` 会在 Composition 面板里同时退场，重新启用后自己回来，进程不重启。
宿主自己的 `cairn.host/cluster-snapshot@1` 也走同一协议，由一个 `inject(["cluster"])`
的普通组件发布，所以第三方组件不需要特殊 API 就能读集群快照。
界面验证：[Extensions 面板](docs/screens/extensions.png)（两个组件 active）、
[停用 provider 之后](docs/screens/extensions-cascade.png)（依赖者转为 `pending`、
fiber 数 7→6，进程未重启）。

组件现在可以从宿主从未编译过的代码里加载，有两条路。

manifest 的 `module` 指向同目录的 `.dll` 时走**原生加载器**：宿主在组件自己的目录内解析
该文件，调用它的 `cairn_extension_v1` 导出；卸载时先跑组件登记的逆操作，再 `on_unload`，
最后 `FreeLibrary`——与核心处理其他一切东西的「装载是效应、卸载是逆操作」形状一致。
`cargo build -p cairn-ext-sample` 会产出一个可用的示例，`crates/cairn-ext/tests/native_loader.rs`
断言模块确实离开了进程。原生代码**在进程内、拥有宿主同等信任**，它不是沙箱。

manifest 指向 `.wasm` 时走 **WASM 加载器**，那个是。链接器只提供两个 import：
`cairn.host_get`（读取已声明的 key，同样两趟 size query）与 `cairn.host_log`——没有 WASI、
没有时钟、没有随机数、没有线程。导入 `wasi_snapshot_preview1` 的模块不是被策略拒绝，而是
根本无法实例化：宿主没有这个函数可以交出去。每次激活都是新实例，因此卸载就是 `drop`，
什么都不会留下：没有句柄表、不会泄漏、失败后也没有半装载状态。两个预算限制伤害范围：
64 MiB 线性内存，以及每次「宿主→组件」调用 2 亿条指令，`loop (br 0)` 会 trap 而不是挂住
界面。`examples/wasm-component` 是一份零依赖的 ABI 实现（用
`rustup target add wasm32-unknown-unknown` 构建），`crates/cairn-ext/tests/wasm_loader.rs`
真的加载它：已声明的 key 能读到，未声明的被拒绝，WASI 导入者和死循环都失败。

两种加载器都不会「文件在那儿就运行」。`extensions/trust.json` 是该目录的策略：没有这个
文件时，动态组件必须有操作系统信任的 Authenticode 签名（`.dll`）或固定下来的 SHA-256
（`.wasm`——WebAssembly 没有系统级签名），`"allow_unsigned": true` 是针对该目录的显式例外。
校验发生在 `LoadLibraryExW` 之前、编译之前；代码已经进了进程再去看签名，那只是报告，不是闸门。
`trust.json` 写坏了会回退到严格策略，打错字只会更难加载，不会更容易。

隔离也不等于背书：签名正确的组件照样可以返回错误的值，写得糟的组件每次调用都能耗尽自己的
指令预算。

第三方仍然不提供 GPUI 代码，但可以提供一个真正的面板：manifest 的面板要么指向宿主渲染器
（`cairn.chat`），要么指向一个 `view` key，其值是一棵很小的 JSON 树——`heading`、`text`、
`badge`、`divider`、`column`、`row`、`list`、`key_value`、`group`，每个都可以带 `tone`
与 `gap` token，由宿主解释渲染。是 token 不是像素：组件说「这是警告」，宿主决定警告长什么样，
这既让第三方面板和应用其余部分一致，也让这棵树安全可渲染。`cairn_ext::view::parse` 限制
深度、节点数与文本长度，并且没有事件处理器——面板是当前绑定值的纯函数。内置的 `acme.hello`
就带一个：打开 **Extend → Component status**。

## AI 助手（BYOK）

**Extend → AI Assistant** 是一个按同一套扩展规范接入的第一方组件
（`cairn.ai.assistant`）：manifest 声明面板、`cairn.ai/session@1` 和不可撤回的模型请求；
代码是普通组件，停用它就是 `retire()` + 关闭 DSH 子进程。

- **依赖随包自带**：`dist/runtime/python` 内置 CPython 3.12 + `deepseek-harness-sdk`
  + DSH 运行时。激活组件即可使用，不联网下载、不要求系统 Python/pip、不需要单独安装。
  发布时整体分发 `dist/`（exe + `runtime/` + `extensions/`），不要只复制 exe。
- **Copilot 式停靠**：顶栏机器人图标开关右侧 AI 面板；主工作台是 flex 子项，会自适应
  缩窄而不是被覆盖。关闭按钮收回，会话保留。
- **BYOK**：key 存入 Windows Credential Manager（DPAPI），不写项目文件、不进日志；
  启动受管 DSH 子进程时才读取一次交给 SDK。也支持 `DEEPSEEK_API_KEY`。
- **四种 API 协议**：可选 Anthropic Messages、OpenAI Chat Completions、OpenAI
  Responses、Gemini API。协议决定请求后缀与鉴权头（`x-api-key` + `/v1/messages`、
  `Authorization: Bearer` + `/v1/responses` 等），网关按选择配置而不是猜客户端要哪种；
  context window 与最大输出 tokens 可按模型配置。非密钥配置持久化到
  `%LOCALAPPDATA%\Cairn\ai\config.json`，key 不在其中。
- **`@` 引用**：输入 `@` 弹出集群资源选择器，可按名称/命名空间/类型过滤
  （`@ledger`、`@payments/ledger`）；附加的资源显示为 chip，YAML（Secret 已脱敏）
  随问题发送。未附加/未选中对象时附集群摘要、异常 Pod 和 Warning 事件。
- **逐 token 流式**：消费运行时的 `assistant/attempt` 文本块（兼容旧的
  `assistant/chunk`），回复边生成边显示；失败回合显示 HTTP 状态与消息，不再渲染空气泡。
- **受控操作**：模型只能提议 `delete` / `restart` / `scale`，渲染成动作卡片；第一次点击
  进入待确认，第二次才执行。live 集群走真实 API 写，simulator 只改内存并明确提示。
  §6.1 的边界照实说：写出去就不可撤回，没有回滚按钮。

完整安装、动作白名单、安全边界和未实现项见 [docs/AI.md](docs/AI.md)。
没有 key 也可以验证界面：`CAIRN_AI_ECHO=1` 会返回明确标注的离线回声，不调用模型。

界面验证：[Copilot 式右侧停靠](docs/screens/ai-dock.png)、
[BYOK / 自带 Runtime](docs/screens/ai-byok.png)、
[真实 DSH 就绪](docs/screens/ai-ready.png)、
[@ 资源引用](docs/screens/ai-mention.png)、
[逐 token 流式](docs/screens/ai-streaming.png)、
[Pod 容器详情与监控](docs/screens/pod-containers.png)、
[Node 详情与节点 Pod 列表](docs/screens/node-details.png)、
[离线回声](docs/screens/ai-assistant.png)、
[Extensions 中的 AI 组件](docs/screens/extensions-ai.png)。

## 范围与边界

已实现：Freelens 的主界面结构、资源浏览、详情、YAML、事件、日志、Catalog、命令面板、
组合检查器、主题、模拟集群的实时数据；真实集群连接（kubeconfig / TLS / discovery /
快照轮询 / metrics-server / 写操作）与界面上 `DEMO` / `LIVE` 一步切换；第三方组件
接入（manifest、值协议、能力中介、声明式启停、Extensions 面板）；Pod 容器级指标面板；
以及 BYOK AI 助手（DSH SDK、上下文附加、受控动作提议）；YAML 编辑/Apply 与 Create
（真实 `PUT` / `POST`）、基于 `kubectl` 的端口转发（作为组件 fiber 装卸）、
Helm install/upgrade/rollback/uninstall（本机 `helm` CLI，DEMO 只读）。

未实现（诚实说明）：

- **真正的 PTY 终端**：Exec 面板一次执行一条命令（`sh -c`），没有光标寻址、全屏应用
  （`vim`、`top`）和窗口尺寸协商。要做得对，需要 SPDY/WebSocket 多路复用 + 终端模拟器，
  是独立子系统。端口转发虽然已可用，但走的是 `kubectl` 子进程，不是内置 SPDY 客户端。
- **内置 SPDY / Helm 模板引擎**：端口转发与 Helm 写操作都委托本机 CLI（`kubectl` / `helm`），
  功能真实可用、缺失时如实报错，但 Cairn 自己没有实现 SPDY 多通道复用，也没有 Helm 的
  chart 渲染与三路合并语义；DEMO 集群上二者一律禁用，不模拟成功。
- **沙箱**：`.wasm` 组件有真正的执行边界（无 WASI、两个经能力检查的 import、内存与指令
  预算都有限），但 `.dll` 组件没有——它在进程内、拥有宿主同等信任，只有进程边界才能改变这点。
  来源校验另算、也更弱：`.dll` 需要有效的 Authenticode 链或固定哈希，`.wasm` 只能固定哈希，
  两者都不说明代码算得对不对。
- **第三方自定义界面**：组件提供能力与数据，界面由宿主渲染。声明式面板已能覆盖大多数原先
  需要自定义视图的场景；再往下的定制需要给 schema 加节点类型，或做受控的 view factory 注册
  ——后者会把宿主变成插件运行时的宿主。

这些都在既定的组件边界之内，接进来不需要改动 `cairn-core`——这正是分层的意义。

---

## 许可证

[Apache License 2.0](./LICENSE)。再分发或发布修改版本时，请保留根目录的 `LICENSE` 副本。

