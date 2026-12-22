# harness-watch

`harness-watch` 是面向本地 AI 编程代理的只读状态观测项目。计划将 statusline、Hook 和进程信号归约为统一的会话状态与主子代理关系，供桌宠、托盘和看板通过 Rust 库或本地事件流订阅。首期适配 Antigravity CLI（`agy`）。

项目不托管模型调用，不接管终端工作流，也不拦截或替代 `agy` 的 `ask_permission` 菜单。

## 当前进度

当前处于 Phase 0，工作区可编译，`hwatch` 仅为空入口，尚无可用子命令。完成本机探测与调研后，须由用户确认 `docs/architecture.md` 再开始实现。

- Phase 1 实现协议、平台抽象、核心状态机和本地 Hub，优先支持 Windows 与 Linux。
- Phase 2 接入 `agy`，实现采集与 CLI 命令，用含子代理的真实会话验证从采集到订阅的完整流程。

## 本地开发

使用最新稳定版 Rust（Edition 2024）。在仓库根目录运行以下命令检查骨架。

```sh
cargo check --workspace
cargo test --workspace
cargo build -p hwatch-cli
```

默认调试产物为 `target/debug/hwatch`（Windows 下为 `hwatch.exe`）。开发约定见 [AGENTS.md](AGENTS.md)。

## Workspace 规划

| 目录 | 职责 |
| --- | --- |
| `crates/hwatch-protocol` | 与操作系统无关的节点、状态和事件契约 |
| `crates/hwatch-platform` | 平台抽象层（PAL），统一进程探测、路径、命令转义、守护进程与本地传输 |
| `crates/hwatch-core` | 状态归约、代理树、会话仲裁、防抖与失联回收 |
| `crates/hwatch-connectors` | 适配各代理的输入格式、工具分类和安装计划 |
| `crates/hwatch-hub` | 本地事件接收、端口发现、快照与增量推送 |
| `crates/hwatch-cli` | 生成 `hwatch`，规划 daemon、watch、status、shim、install 子命令 |
