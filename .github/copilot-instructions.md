# Cairn — Agent / Copilot 约束

**先读根目录 [AGENTS.md](../AGENTS.md)，它是本项目的强制规范。**

Cairn 直接实现论文《A Programming Paradigm for Spatiotemporal Composability》。
任何改动都必须遵守其核心思想：上下文中介、可回滚效应（装载即留痕 / 卸载即归零 /
LIFO / 幂等）、声明式响应式余效应（inject / 提供者身份 / 依赖者先退场）、
组件平权无特权扩展点、声明式 Loader 协调与事务性热替换；
并如实标注论文 §6.1 的 emission 边界（外部写操作不可撤回、DEMO 与 LIVE 必须区分）。

不得为方便而新增全局可变状态、绕过 fiber 生命周期的后台线程、分散的 cleanup 钩子、
重建整个 Entry 列表、跨边界传 Rust 类型，或修改 cairn-core 语义。
若需求与约束冲突，指出冲突并给出符合论文的替代方案，等待确认，不要静默违背。

参考：[docs/ARCHITECTURE.md](../docs/ARCHITECTURE.md)、
[docs/EXTENSIONS.md](../docs/EXTENSIONS.md)。
