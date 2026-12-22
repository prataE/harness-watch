# 开发指南

先读 README.md 和现有的 docs/architecture.md。Phase 0 只进行环境探测、骨架搭建与设计。架构经用户确认后才可实现业务逻辑。

## 模块边界

- 只读观测。保留原生权限交互，禁止拦截或代答 ask_permission。
- hwatch-protocol 只定义数据契约。hwatch-core 仅依赖协议与平台接口。
- 所有 OS 差异集中在 hwatch-platform。禁止在 core、hub、connectors 散落 `#[cfg(windows)]` 或其他平台分支。通过 PAL 获取进程信息、路径、命令转义、守护进程与传输能力。
- 新代理的解析与映射放在 hwatch-connectors，注册适配器即可。core 和 hub 不解析供应商私有字段。

## 运行约束

- 绝对诚实。每次状态变化都应能追溯到观测证据与已确认的归约规则。缺少信号时不得推断成功、审批或子代理活动，前端同样遵守。
- 两种 agy shim（hook、statusline）冷启动目标均为 < 5 ms。Hub 投递超时上限为 50 ms。投递失败静默丢弃（Fail-Open），不得阻塞主代理或向终端输出诊断信息。即使 Hub 离线，statusline 也须在 stdout 完整保留原状态栏文本。
- 默认只保留工具名或分类、项目目录名、状态与计数等元数据。丢弃代码差异、完整路径和命令参数。仅显式开启调试时允许记录原始输入。提交前检查日志和测试样本，清除凭据及私有数据。

## 测试与提交

1. 先运行受影响包的测试，例如 `cargo test -p hwatch-core`。修复缺陷时保留最小回归用例。核心测试注入 Mock ProcessInspector 和 PathsProvider，运行真实归约逻辑，避免依赖宿主进程与用户目录。
2. 交付前运行 `cargo fmt --all -- --check`、`cargo check --workspace` 和 `cargo test --workspace`。报告实际平台、失败及跳过项。涉及 shim 时用 release 产物分别测冷启动与离线投递，并核对 stdout。
3. 检查 `git status --short` 和差异，保留其他人的修改。仅在获授权后提交，每次聚焦一个行为，用简短祈使句说明改动，附验证命令与结果。保留 Cargo.lock，排除构建产物与本地运行数据。
