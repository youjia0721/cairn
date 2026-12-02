# 架构：把论文变成产品

> 论文：*A Programming Paradigm for Spatiotemporal Composability*
> 实现：`crates/cairn-core`（运行库）、`crates/cairn-app`（第一个应用）

## 1. 两个维度，两个机制

论文把"动态组合"拆成两个正交维度，并各自给出一个运行期机制：

| 维度 | 问题 | 机制 | 代码 |
|---|---|---|---|
| 时间 | 组件被移除时，它对共享环境的改动能否**完整撤回**？ | 可回滚效应：每次变换都带一个由运行库持有的逆操作 | `effect.rs` / `Context::effect` |
| 空间 | 组件之间的**依赖**能否被声明、发现、响应？ | 响应式余效应：声明 `inject`，每次上下文变化都按声明分类为激活/失活/无关 | `fiber.rs` / `Runtime::notify` |

两者统一在一处：**上下文**。所有效应和余效应都只能经由上下文中介，因此运行库看得见全部。
这就是论文所说的 context paradigm，也是 Cairn 里"没有清理代码"的原因。

### 1.1 可回滚效应（§3.1，算法 1）

```rust
ctx.effect(|scope| {
    let subscription = store.subscribe(callback);
    scope.on_dispose(move || subscription.drop());
});
```

- 效应体里录下的每个逆操作，被折成一个复合逆操作：按**扭结复合**
  `(f₁,g₁)∘(f₂,g₂) = (f₁∘f₂, g₂∘g₁)`，因此恢复顺序是 LIFO。
- 复合体被压入上下文的累积器，由运行库持有——不是由调用者持有。
  `Disposer` 只是一个"提前撤回"的句柄，重复触发无害（armed 标志保证最多执行一次）。
- 上下文卸载 = 清空累积器。父上下文的效应里包含子组件的实例化，所以**级联是结构性的**，
  不需要遍历子节点。

对应代码：`crates/cairn-core/src/effect.rs`、`context.rs::effect/drain`。

### 1.2 响应式余效应（§3.2，算法 2/3）

组件声明它需要的键：

```rust
Component::builder("kube:catalog")
    .inject(["cluster"])
    .apply(|ctx, _| { /* 读 cluster，提供 catalog */ })
```

fiber 的目标视图 `target(γ,n)` 是"每个声明键当前由哪个 fiber 提供"的摘要。三件事让它有用：

1. **按提供者身份而非值比较**：`FiberId` 单调递增、永不复用，所以提供者被替换时
   （哪怕值相同）依赖者一定会重新装载。
2. **变化传播**：`Runtime::notify` 只唤醒那些"声明了该键、且解析到同一个 realm"的 fiber，
   其余 fiber 不受打扰。中性变化（解析结果没变）不会引起任何动作。
3. **退场顺序**：卸载时先把自己标记为 `Unloading`（不再提供服务），再通知依赖者，
   等它们完成退场，最后才执行自己的逆操作——所以依赖者在退场过程中仍能读到当初装载时的那份绑定
   （Theorem 70）。这条在 `dependents_tear_down_before_their_provider_and_still_read_it` 里被断言。

### 1.3 隔离与拦截（§3.2.3）

`ctx.isolate(key)` 派生一个子上下文，只覆盖一个键的 realm 映射；`ctx.intercept(key, meta)` 覆盖元数据。
恢复是隐式的——丢掉子上下文就够了，没有逆操作要跑。Cairn 用它做"同一个资源在两个面板里
独立的状态"。多集群**没有**走 isolate：两个集群没有共享的 `cluster` 提供者可言，它们各自是
一个根上下文（见 1.5），隔离是构造出来的，不是覆盖出来的。

### 1.4 声明式装载器（§5.2）

`crates/cairn-core/src/loader.rs`：

- `Entry { id, component, config, disabled, children }` —— 唯一的事实来源；
- `Loader::render(&entries)` —— 按键协调：新增、重建、卸载（子先于父），保留没变的；
- `Loader::hot_swap(path)` —— 事务性热替换：失败则用旧配置重建，绝不停在半替换状态
  （算法 10 的进程内版本）。

Cairn 启动时的配置就是两行：

```rust
Entry::new("cluster", cluster_component(), ClusterConfig { source }),
Entry::new("catalog", catalog_component(), ()),
```

每个打开的面板再加一个 `ui:pane` fiber。

### 1.5 会话：多集群就是多个根上下文

一个**会话**（`Cairn::sessions` 里的一项）持有：一个根 `Context`、一个 `Loader`、它的
entries、标签页、详情抽屉与助手。同一时刻只有一个会话挂载在窗口上，其余的是**停靠但存活**的
——它们的 fiber、watch、store 都没有被卸载，只是在等你切回来。

- **切换**：交换"挂载中的 workspace"与目标槽位里的 workspace。不重连、不重建 fiber、
  不丢标签页与抽屉；被切走的会话继续同步它自己的集群。
- **新开**：`+` 从 kubeconfig context（或模拟集群）建一个新的根上下文，互不共享键空间。
- **关闭**：先 retire 该会话的 pane fiber，再用空配置 `loader.render(&[])` 卸载 cluster /
  catalog / 扩展（各走自己的逆操作），最后 `ctx.dispose()`。按 LIFO 归零，不留下仍在轮询的
  后台任务。

这也是为什么多集群不靠"一个上下文里放两个 cluster 组件"：那需要给每个键做命名空间化，
而按会话拆分上下文时，隔离是**构造性**的——两个会话本来就没有共享的可变状态。代价是切换
要交换挂载对象，收益是任何面板、扩展、AI 会话都不必知道"多集群"这回事。

命令面板跨会话搜索：`palette_hits` 依次扫描每个会话的 store，命中项带着会话标题，
选中后先 `switch_session` 再打开对象。排序时同分优先当前会话——输入一个名字不应该
把操作者从正在看的集群上莫名带走。这里没有引入新的共享状态：搜索只是**读**每个会话
各自的 store，切换仍然走上面那条交换路径。

### 1.6 窗口偏好不进入上下文

"隐藏哪一列"不是领域状态：集群里没有任何对象因为它而改变，也没有哪个面板应该把它
声明成依赖。所以它不进 `Context`，而是和主题一样属于窗口，持久化在
`%APPDATA%\cairn\ui.json`（或 `$XDG_CONFIG_HOME/cairn/ui.json`，`CAIRN_CONFIG_DIR`
可覆盖）。写文件是尽力而为的：读不到或写不了就退回默认列，工作台照常打开——
一个只读的用户目录不该让 IDE 起不来。

这条边界是有意的：把纯 UI 偏好塞进上下文，会让"隐藏一列"给所有 `inject` 了同一
键的 fiber 发一次无意义的唤醒，也会让一篇关于组合性的架构文档开始为像素服务。

## 2. 界面上的一次点击，发生了什么

打开 "Pods" 面板：

1. `Cairn::open` 创建一个 gpui entity（视图），然后 `mount_pane` 在根上下文里 `use_component`。
2. 这个 pane fiber 的 `inject` 是 `["cluster", "catalog"]`。两者都在 → fiber 进入 `Active`，
   安装一个标记绑定。
3. 视图渲染时从 `workspace.cluster()` 取 store，读版本号决定是否重建行缓存。

关闭面板：

1. `fiber.retire()` → 状态 `Unloading` → 通知依赖者（没有）→ 执行累积的逆操作 → `Inactive`。
2. 视图 entity 随 tab 一起被丢弃，绑定消失。没有泄漏，没有后台线程。

停用集群组件（Composition 面板里的按钮）：

1. 装载器把 `cluster` entry 标为 `disabled` 并协调 → 集群 fiber 卸载，撤回 `cluster` 绑定；
2. `notify` 唤醒所有声明了 `cluster` 的 fiber（catalog + 所有面板）→ 它们的目标视图变成 ⊥；
3. 依赖者依次退场，界面上的列表变成"未连接"状态，而**进程仍在运行**；
4. 重新启用 → 装载器重建 fiber → 绑定重新出现 → 依赖者自动重新装载，数据回到界面。

这条链路就是论文 §5.3 里 Koishi 的"停用一个插件"在桌面 IDE 里的等价物。

## 3. 为什么性能是结构性的

- **虚拟化**：所有长列表走 `uniform_list`，行高固定 30px，只渲染视口内的行。
  5000 个 Pod 和 5 个 Pod 的滚动成本一样。
- **按版本号失效**：store 每次变更递增版本号；窗口只有一个 220ms 的泵，
  版本没变就不重绘。没有 N 个订阅者互相唤醒。
- **渲染期零分配关键路径**：行缓存（`Arc<Vec<Row>>`）只在 store 版本/命名空间/过滤词变化时重建。
- **不重启的代价为零**：面板开关不触碰任何全局状态，不重建连接，不重读配置。

## 3.5 数据从哪来

`cairn-kube` 现在有两条数据路径，界面完全不知道自己在看哪一条：

| | 模拟集群 `mock.rs` | 真实集群 `client.rs` + `live.rs` |
|---|---|---|
| 来源 | 进程内生成，1.2s 一次漂移 | kubeconfig → rustls(mTLS) → API server |
| 同步 | 直接写 store | 每 3s 一轮全量快照（`replace_kind`），失败退避 6s |
| 类型 | 22 种内置 | 内置 + `/api`、`/apis` discovery 到的 CRD（`intern` 成 `&'static str`） |
| 写操作 | 改本地快照（Apply/Create 走 `store.upsert`） | DELETE / `/scale` merge-patch / `restartedAt` 注解 / rollout undo 的 PUT / `pods/log` GET / POST create / PUT replace |
| 指标 | `tick()` 每 1.2s 漂移，写 `metrics.*` 与 `metrics.containers.<name>` | metrics-server，每轮同步后折到对象上（Pod 总量 + 每容器）；缺省时曲线标"no metrics-server" |
| Helm | mock 里种的 7 个 revision | 真实的 `helm.sh/release.v1` Secret |

两条路径都通过同一个 `ClusterHandle`（store + status + 可选 client）暴露，
所以面板、Catalog、Composition 检查器一行代码都不用区分。

Exec 面板知道自己后端是谁：有 client 时委托 `kubectl exec`，没有时用模拟 shell——
因为 SPDY 多路复用不该假装被实现过。端口转发与 Helm 写操作同理，分别委托本机
`kubectl` / `helm`，DEMO 一律拒绝，不用合成数据冒充成功。

端口转发不是一个散落的裸进程：每条转发都由 `cairn.net/port-forward@1` 组件经
`use_component` 装载，`inject(["cluster"])` 声明依赖，`ctx.effect` 登记的 `on_dispose`
负责 kill 子进程并 join 读取线程。Stop、关闭面板、停用 cluster 组件都收敛到同一个
`fiber.retire()`：运行库按 LIFO 执行逆操作，本地效应归零。已经代理到集群的字节属于
emission（§6.1），界面明确写出「不可撤回」，不提供伪造的回滚 UI。

## 4. 分层与替换点

```
cairn-app   工作台、导航、面板视图      依赖 cairn-ui, cairn-kube, cairn-ext, cairn-ai
cairn-ai    BYOK AI 组件 + DSH 子进程   依赖 cairn-ext，不依赖 GPUI / cairn-kube
cairn-ui    主题、表格、代码/日志视图   依赖 gpui-kit
cairn-kube  对象模型、store、集群提供者  依赖 cairn-core
cairn-ext   第三方组件边界层            依赖 cairn-core，但不改其语义
cairn-core  上下文运行库                无 GUI 依赖
```

外部组件经 `cairn-ext` 的 HostBridge 变成普通 `Component`，运行时就是普通 fiber：
manifest 声明 `inject`，桥接层用 `ctx.set` 安装 schema 化的绑定，用 `ctx.effect` 登记
`on_unload` 逆操作，再由 `Loader::render` 统一协调。宿主自己提供的
`cairn.host/cluster-snapshot@1` 同样由一个 `inject(["cluster"])` 的普通组件发布，
不引入特权扩展点。完整规范见 [EXTENSIONS.md](EXTENSIONS.md)。

AI 助手是**第一方扩展**：manifest 与面板声明走同一套规范，但代码编进宿主（P1），
并且只提供 `cairn.ai/session` 绑定。DSH 子进程由组件的 `on_dispose` 关闭，所以停用组件
等价于「杀掉子进程 + 撤回绑定」。集群上下文与写操作都在宿主面板侧，组件本身没有
`cluster` 能力；模型只能提议，不能执行。Python 与 DSH SDK 随发行包的
`runtime/python` 一起分发，`runtime.rs` 只做发现与 `import` 校验，不在运行期下载。
`runtime/` 缺失是打包缺陷：组件报错并提示重装 Cairn，而不是自行联网修复。
细节与边界见 [AI.md](AI.md)。

想换掉 Kubemetes 领域层？只要新的 crate 提供 `cluster` 和 `catalog` 两个键，
界面一行都不用改——这是余效应的全部意义。想换掉界面框架？`cairn-core` 完全不知道 GPUI 存在。

## 5. 已知的理论边界

- **互依赖**（§6.5）：A 提供 x 需要 y、B 提供 y 需要 x 时无法激活。实现给依赖链深度设了上限
  （48），超过时跳过排空并记录一条 `Notice`，而不是死锁。
- **逆操作的正确性不由运行库验证**（§5.1.1）：`ctx.effect` 只保证按序执行作者提供的逆操作。
  这与论文一致——证据是作者的责任，运行库负责的是"一定执行、一定按 LIFO、一定只执行一次"。
- **崩溃一致性**：进程内组件没有持久化，进程退出等于全部卸载。这是有意的边界。
- **已发出的字节**（§6.1）：POST / PUT / DELETE、`helm` CLI 的写操作、端口转发代理过的
  流量都不追踪、不回滚。Cairn 只保证自己安装的本地效应（子进程、读取线程、绑定）
  在卸载时全部撤回；对真实集群的改动没有补偿事务。
