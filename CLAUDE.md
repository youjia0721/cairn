# 本项目强制约定

在本仓库做任何改动前，**必须先读 [AGENTS.md](./AGENTS.md)** 并遵守其中的全部约束。

该文件的核心要求：必须遵守《A Programming Paradigm for Spatiotemporal Composability》
的核心思想，不得违背——尤其是「上下文中介」「装载即留痕、卸载即归零」「依赖声明式且
按提供者身份重连」「组件平权、无特权扩展点」「声明式协调与事务性热替换」，
以及如实标注 emission 等不可撤回的边界。

当实现便利与上述约束冲突时，以 AGENTS.md 为准；无法遵守时须明确指出冲突并请求确认，
不得静默绕过，也不得把折中方案描述成「已按论文实现」。

权威资料：[docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md)、
[docs/EXTENSIONS.md](./docs/EXTENSIONS.md)、
`crates/cairn-core/src/lib.rs` 模块文档。
