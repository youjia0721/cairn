# AI 助手（BYOK，DSH SDK）

> 组件：`cairn.ai.assistant` · 版本 0.1.0 · 面板：Extend → **AI Assistant**
> 规范：`docs/EXTENSIONS.md`（manifest / key / 生命周期 / 面板）
> 实现：`crates/cairn-ai`、`crates/cairn-app/src/views/assistant.rs`

## 1. 它是什么

一个**第一方、进程内**的扩展组件，按扩展规范声明：

- manifest：`extensions/cairn.ai.assistant.json`
- 提供：`cairn.ai/session@1`
- 面板：`renderer: "cairn.chat"`（宿主编译的通用聊天渲染器，不是厂商分支）
- 外部副作用：模型请求（网络，不可撤回）；集群写操作（由宿主在人工确认后执行，同样不可撤回）

模型侧使用 **DeepSeek Harness（DSH）官方 Python SDK** `deepseek-harness-sdk`。Cairn 不把
Python 运行时链进 GUI，而是启动一个受 fiber 生命周期管理的子进程：

```
AI 组件（fiber）── spawn / kill ──> python dsh_bridge.py ──SDK──> dsh
        │                                  │
        └── 只提供会话状态            新行分隔 JSON 事件
                                               ▲
宿主 AI 面板 ── 组装 K8s 上下文 / 渲染对话 / 二次确认后执行动作
```

组件**不接触集群**。上下文由面板从 store 里取（选中对象的 YAML、集群摘要、异常 Pod、
Warning 事件），Secrets 的 `data` / `stringData` 在离开进程前被替换成 `<redacted>`。
模型只能**提议**一个动作；真正执行由宿主校验目标是否存在、是否在允许的类型内，并要求
两次点击确认。这是论文 §6.1 的 emission 边界：写出去就收不回来，界面不会假装可撤销。

## 2. 运行时（随 Cairn 自带）

AI 组件的依赖**随 Cairn 发行包一起分发**，不需要用户安装 Python、pip 或 DSH SDK：

```
Cairn.exe
runtime/
  python/
    python.exe              CPython 3.12.10（官方 embeddable）
    Lib/site-packages/      deepseek-harness-sdk 0.2.2rc2 + pydantic + DSH 运行时
extensions/
  cairn.ai.assistant.json
```

- **激活即用**：组件加载时从 `Cairn.exe` 同级的 `runtime/python` 找到解释器并校验
  `import deepseek_harness`；通过后立即可用。没有首次下载、没有 pip、没有系统 Python 依赖。
- 运行时路径也可以显式覆盖：`CAIRN_PYTHON` 指向另一个带 SDK 的解释器（开发用）；
  默认始终优先使用自带的 `runtime/python`。
- 如果 `runtime/python` 缺失，面板会显示 **Runtime missing**，提示重新安装 Cairn。
  组件**不会联网下载**依赖；缺失属于打包缺陷，不是用户需要修的环境问题。
- **发布时请整体分发 `dist/`**（`Cairn.exe` + `runtime/` + `extensions/`）。只复制
  `Cairn.exe` 会缺少 AI 运行时和面板声明。
- 升级 SDK 时替换 `runtime/python/Lib/site-packages` 并重启 Cairn；版本固定为
  `0.2.2rc2`，避免上游升级偷偷改变协议。
- 卸载 AI 组件只停止 DSH 进程、撤回绑定；`runtime/` 是发行包的一部分，不随组件卸载删除。

**BYOK（二选一）**：

- 在面板右上角 **Set key** 里粘贴，或
- 启动前设置环境变量 `DEEPSEEK_API_KEY`。

使用 OpenAI 兼容代理时再设置 `DEEPSEEK_BASE_URL`，或在面板里改 **Base URL**。

可选环境变量：

| 变量 | 作用 |
|---|---|
| `DEEPSEEK_API_KEY` / `CAIRN_AI_API_KEY` | BYOK 密钥；面板里输入的优先 |
| `DEEPSEEK_BASE_URL` / `CAIRN_AI_BASE_URL` | 兼容端点，默认 `https://api.deepseek.com` |
| `CAIRN_AI_MODEL` | 模型 id，默认 `deepseek-v4-flash` |
| `CAIRN_AI_PROVIDER` | DSH provider 路由，默认 `deepseek-official` |
| `CAIRN_PYTHON` | 仅开发用：覆盖自带运行时 |
| `CAIRN_AI_ECHO=1` | **仅用于界面验证**：不调用模型，返回带标记的离线回声 |

## 3. 怎么用

1. 点顶栏的 **AI 图标**（或 Extend → AI Assistant）。AI 面板停靠在窗口右侧，
   主工作台会按 flex 自适应缩窄，不会被覆盖；右上角关闭按钮可收回。
2. 在资源列表里点开一个 Pod / Deployment / 任意对象，面板顶部会显示
   `context: Pod payments/api-7f9c`，该对象的 YAML 会随问题一起发送。
3. **`@` 引用**：在输入框输入 `@` 会弹出集群资源选择器，可继续输入名称过滤
   （`@ledger`、`@payments/ledger`、`@deployment`）。按 Enter 附加第一个匹配项，
   或点击选择；已附加的资源显示为输入框上方的 chip，可逐个移除。一次最多附加 4 个，
   它们各自的 YAML（Secret 已脱敏）会替代「当前选中对象」作为上下文。
4. 输入问题，Enter 发送。没有选中对象、也没有 `@` 时，附带集群摘要、异常 Pod 和最近的
   Warning 事件。模型文本会逐 token 流式出现，最终动作卡片在回复结束后出现。
5. 模型回复里的动作会渲染成 **Proposed · delete Pod payments/api-7f9c** 卡片：
   - 第一次点 **Review & apply**：进入待确认状态（按钮变成 **Confirm write**）。
   - 第二次点 **Confirm write**：宿主执行；live 集群走真实 `DELETE` / merge-patch，
     simulator 只改内存 store 并明确提示。
6. 执行成功后卡片标记 `applied`，状态栏 toast 显示结果。API 拒绝时卡片标记 `failed`
   并显示服务端错误，不会标成成功；卡片保留 `Retry`，可以修正目标后重试。

允许的动作（其余一律拒绝）：

| 动作 | 资源 | 说明 |
|---|---|---|
| `delete` | Pod / Job / CronJob / Deployment / StatefulSet / DaemonSet / ReplicaSet / Service / Ingress / ConfigMap / Secret | 删除；不可撤回 |
| `restart` | Deployment / StatefulSet / DaemonSet | patch `kubectl.kubernetes.io/restartedAt` |
| `scale` | Deployment / StatefulSet | patch `/scale` 子资源，0–1000 |

## 4. 安全与边界（必读）

- **运行时不联网**。Python 与 DSH SDK 都在发行包的 `runtime/python` 内；打开组件不会
  访问 PyPI 或 python.org。只有模型请求本身会离开本机。
- **密钥存 Windows Credential Manager**。面板输入的 key 由 `CredWriteW` 写入当前用户的
  凭据库（DPAPI 保护），`AiConfig` / `AiState` 不保存明文，也不写 manifest、项目文件或日志。
  启动受管 DSH 子进程时，Cairn 才从凭据库读取一次并通过子进程 stdin 交给 SDK；
  子进程在会话期间必然持有密钥，这是模型调用的前提，不是 Cairn 的持久存储。
  面板里的 **Forget key** 会删除凭据。仍然支持 `DEEPSEEK_API_KEY` 环境变量作为覆盖。
- **DSH 子进程不是沙箱**。SDK 的极简 profile 对文件系统有较宽权限；Cairn 给它一个一次性
  工作区 `%LOCALAPPDATA%\Cairn\ai\workspace` 和独立的 `dsh-home` / `sessions`，但这只是
  隔离默认值，不是安全边界。不要用不可信 prompt 驱动它去碰生产环境。
- **模型请求是 emission**。附带的上下文（包括你选中的对象 YAML）会发往配置的端点；
  Secrets 已脱敏，但 ConfigMap、日志、事件仍可能包含敏感信息。发之前自己判断。
- **集群写操作是 emission**。两次点击只表示「确认」，不提供回滚；Cairn 不会伪造撤销按钮。
- **P1 限制**：组件进程内、完全受信任；不能加载外部 dll/WASM。第三方要发布自己的 AI 面板，
  需要 P2 的声明式视图协议或独立进程加载器。
- **会话不持久化于 Cairn**。DSH 自己把会话日志写到
  `%LOCALAPPDATA%\Cairn\ai\dsh-home`；Cairn 退出即卸载组件并杀掉子进程。
  没有跨启动的聊天记录 UI。
- **会话日志可能含上下文**。DSH 的 JSONL 日志会记录组装后的请求；如果你把 ConfigMap、
  Secret（已脱敏）、事件或日志贴进 prompt，它们可能落在这个目录里。按敏感数据处理，
  必要时定期清理 `%LOCALAPPDATA%\Cairn\ai\dsh-home`。

## 5. 当前未实现

- **推理 token 的独立展示**：正文 `text-delta` 已逐 token 渲染；`reasoning-delta` 目前不显示。
- **多请求并发**：一次只允许一个 prompt；取消会替换子进程并保留 DSH 会话 id。
- **模型直接调用工具**：模型只能返回结构化动作提议，不能自己执行 `kubectl`。
- **自动应用**：没有「always allow」开关；每次写操作都要两次点击。
- **第三方自定义聊天 UI**：`cairn.chat` 是宿主渲染器，P1 不为扩展加载 GPUI 代码。

## 6. 验证

```sh
# 单元 + 协议 + 组件生命周期
cargo test -p cairn-ai -p cairn-ext --release

# 界面（不需要 key，不调用模型）
CAIRN_AI_ECHO=1 CAIRN_AI_PROMPT="Why is this pod failing?" \
  CAIRN_PANE=ai ./dist/Cairn.exe

# 验证 @ 选择器 / 慢速流式（每 12 字符 150ms）
CAIRN_AI_DRAFT="@ledger" CAIRN_PANE=ai ./dist/Cairn.exe
CAIRN_AI_ECHO=1 CAIRN_AI_ECHO_DELAY_MS=150 \
  CAIRN_AI_PROMPT="Explain the failure" CAIRN_PANE=ai ./dist/Cairn.exe
```

`CAIRN_AI_ECHO=1` 时面板状态会显示 `echo (offline)`，回复里明确标注
`Offline echo`，不会伪装成真实模型输出。
