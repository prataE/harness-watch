# harness-watch (`hwatch`) 架构设计文档

> **状态**：Phase 0 已确认（进入 Phase 1 实施）  
> **目标环境**：Rust Edition 2024（Cargo Workspace），优先支持 Windows 与 Linux，预留 macOS 实现位  
> **首期适配器**：Antigravity CLI (`agy` 1.6.1 实测)

---

## 1. 定位、边界与工程红线

### 1.1 核心定位
`harness-watch` 是面向本地 AI 编程代理壳（Agent Harness，如 `agy`、`codex`、`claude-code`、`opencode`）的**无侵入、只读（State-Only）旁路状态观测底座**。它将不同 CLI 碎片化的生命周期信号（`statusLine` JSON、Hooks、进程存活状态）归约为统一的有限状态机（FSM）与主/子代理拓扑树，通过 Rust 库接口或本地事件流（HTTP/WS/SSE）向外广播，供桌宠、托盘、状态栏或看板消费。

### 1.2 非目标（明确边界）
- **不重造 Agent Loop**：不托管模型调用，不代理 API 流量，不接管终端交互。
- **不做权限反控**：只做只读观测，绝不拦截、代答或替代 `agy` 原生的 `ask_permission` 交互菜单。
- **不复制受限许可证代码**：外部参考项目（含 AGPL-3.0 或无许可证项目）仅用于理解协议踩坑与架构思路，本项目所有源码均从零原创实现。

### 1.3 工程红线
1. **绝对诚实原则**：任何状态转移必须由观测证据与明确归约规则支撑，禁止猜测或伪造底层 Harness 无法证明的状态。
2. **极速冷启动 & Fail-Open Shim**：
   - `hwatch shim agy hook` / `hwatch shim agy statusline` 目标冷启动 `< 5ms`（原生 Rust 静态/轻量二进制，不拉起脚本运行时）。
   - 向本地 Hub 投递采用严格短超时（`<= 50ms`），任何连接失败、超时、解析异常均静默丢弃并 `exit 0`，绝不阻塞主代理或污染终端输出。
   - `statusline` 模式必须完整保留终端状态栏 stdout 渲染；`hook` 模式对 `agy` 必须输出合法 JSON `{}`。
3. **默认隐私脱敏**：默认仅采集元数据（工具名、工具分类、项目目录 basename、状态、子代理计数、时间戳），丢弃代码 diff、完整路径、命令参数与用户输入；仅在显式开启调试开关时记录原始脱敏 payload（仍过滤 `token|secret|password|authorization|credential|api_key` 等敏感键）。
4. **OS 差异严格收口**：禁止在 `hwatch-core`、`hwatch-hub`、`hwatch-connectors` 中散落 `#[cfg(windows)]` / `#[cfg(unix)]`；一切平台相关能力必须通过 `hwatch-platform` Trait 抽象。
5. **跨平台无宿主依赖测试**：`hwatch-core` 单元测试全部注入 Mock `ProcessInspector`、`PathsProvider` 与确定性时钟，确保在 Windows / Linux / macOS 下均可离线可复现运行。

---

## 2. Cargo Workspace 与 Crate 依赖图

```mermaid
flowchart TD
    CLI["hwatch-cli (bin: hwatch)"]
    HUB["hwatch-hub (HTTP/WS/SSE + hub.json)"]
    CONN["hwatch-connectors (HarnessConnector + agy)"]
    CORE["hwatch-core (FSM + Arbiter + Debounce + Reconciler)"]
    PLAT["hwatch-platform (OS PAL Traits + win/linux/macos)"]
    PROTO["hwatch-protocol (零 OS 依赖数据契约)"]

    CLI --> HUB
    CLI --> CONN
    CLI --> CORE
    CLI --> PLAT
    CLI --> PROTO

    HUB --> CORE
    HUB --> PLAT
    HUB --> PROTO

    CONN --> PLAT
    CONN --> PROTO

    CORE --> PLAT
    CORE --> PROTO

    PLAT --> PROTO
```

| Crate | 职责边界 | 允许依赖的内部 Crate | 禁止事项 |
|---|---|---|---|
| `hwatch-protocol` | 纯数据结构、枚举、JSON 序列化、Schema 版本 | 无 | 禁止 OS API、异步运行时、网络/文件 I/O |
| `hwatch-platform` | OS 平台抽象层（PAL）Trait 及 `windows`/`linux`/`macos` 实现 + Mock 实现 | `hwatch-protocol` | 不包含业务逻辑与状态机 |
| `hwatch-core` | 单一纯归约引擎、子代理树、全局仲裁、防抖驻留、看门狗 | `hwatch-protocol`, `hwatch-platform` | 禁止 `#[cfg(windows)]`、禁止解析供应商私有字段 |
| `hwatch-connectors` | `HarnessConnector` Trait、`agy` 适配器（未来 `codex`/`claude-code`） | `hwatch-protocol`, `hwatch-platform` | 禁止直接操作 FSM 内部状态、禁止 `#[cfg(...)]` |
| `hwatch-hub` | 本地常驻事件总线（127.0.0.1 HTTP Ingest + WS/SSE + `hub.json`） | `hwatch-protocol`, `hwatch-platform`, `hwatch-core` | 禁止解析供应商私有字段 |
| `hwatch-cli` | `hwatch` CLI 入口（`daemon`/`watch`/`status`/`shim`/`install`） | 全部内部 Crate | 保持薄壳编排，避免堆砌核心逻辑 |

---

## 3. 协议契约（`hwatch-protocol`）

协议采用显式 `schema_version`（首期为 `1`），枚举遵循“只增不删改”演进原则。

### 3.1 核心枚举
- **`AgentState`**（snake_case）：
  - `idle`：会话存活但当前无活跃推理或工具执行
  - `thinking`：模型正在推理/流式生成，无工具执行中
  - `tool_use`：正在执行工具调用
  - `delegating`：主代理当前回合看似空闲，但名下仍有活跃子代理（`active_subagents > 0`），防止误判为 `idle`
  - `needs_attention`：等待人工审批、确认或用户输入
  - `done`：当前任务/回合明确结束（短驻留后自动衰减回 `idle`）
  - `error`：当前回合或工具以错误终止
- **`ToolCategory`**（snake_case）：
  - `read` | `edit` | `shell` | `search` | `subagent` | `other`
- **`SignalSource`**（snake_case）：
  - `hook` | `statusline` | `reconciler`

### 3.2 标准化接入事件（Shim → Hub，`POST /v1/events`）
Connector 将各 Harness 的原始输入归一化为统一的 `NormalizedSignal`，保证 `hwatch-core` 和 `hwatch-hub` 零供应商耦合：

```json
{
  "schema_version": 1,
  "provider": "agy",
  "source": "hook",
  "host": "desktop-win",
  "pid_namespace": "windows:8f1c9a02",
  "session_id": "27c06d8a-b7ae-41f6-acc7-c67d9e97abd1",
  "root_session_id": null,
  "parent_session_id": null,
  "pid": 18420,
  "process_start_ms": 1766391000123,
  "cwd_name": "harness-watch",
  "observed_at_ms": 1766391420500,
  "execution_num": null,
  "kind": {
    "type": "tool_finished",
    "tool_name": "run_command",
    "tool_category": "shell",
    "ok": true
  }
}
```

`NormalizedSignalKind` 变体清单：
- `session_started`
- `turn_started`（如 `PreInvocation`）
- `tool_started { tool_name, tool_category }`（可选，若 Connector 支持）
- `tool_finished { tool_name, tool_category, ok }`（如 `PostToolUse`）
- `turn_finished { reason: TurnEndReason, has_error: bool, fully_idle: bool, continuation_active: bool }`（如 `PostInvocation` / `Stop`）
- `subagent_spawned { child_id, role_hint: Option<String> }`
- `subagent_finished { child_id, ok: bool }`
- `attention_required { reason: AttentionReason }`
- `status_snapshot { raw_state: Option<AgentState>, waiting_for_approval: bool, pending_input_count: u32, reported_subagent_count: u32, context_used_pct: Option<f32> }`

### 3.3 节点结构（`AgentNode`）
```json
{
  "id": "agy:desktop-win:27c06d8a-b7ae-41f6-acc7-c67d9e97abd1",
  "root_id": null,
  "parent_id": null,
  "provider": "agy",
  "host": "desktop-win",
  "pid_namespace": "windows:8f1c9a02",
  "pid": 18420,
  "cwd_name": "harness-watch",
  "state": "tool_use",
  "stale": false,
  "active_tool": {
    "name": "run_command",
    "category": "shell"
  },
  "active_subagents": 1,
  "updated_at": "2026-12-22T08:17:00.500Z"
}
```
> 注：
> - `stale` 为观测新鲜度标记，独立于 `state`；长时间无新信号时仅置 `stale = true`，绝不伪造 `idle`。
> - `root_id` 表示已证实的根会话归属（源自 `agy` 的 `rootConversationId`）；`parent_id` 仅在取得直接父节点证据时填充，避免将多层嵌套子代理误标为根会话直属子节点。

### 3.4 下游广播事件流（Hub → 消费端，Snapshot + Delta）
每条广播事件包含单调递增 `seq` 与 `schema_version`。客户端连接 WS/SSE 后，服务端**首帧必推 `snapshot`**，随后增量推送 Delta：

**1) `snapshot`（首帧全量状态）**
```json
{
  "schema_version": 1,
  "seq": 42,
  "timestamp": "2026-12-22T08:17:00.500Z",
  "type": "snapshot",
  "global_state": "delegating",
  "global_stale": false,
  "primary_node_id": "agy:desktop-win:27c06d8a-b7ae-41f6-acc7-c67d9e97abd1",
  "nodes": [
    {
      "id": "agy:desktop-win:27c06d8a-b7ae-41f6-acc7-c67d9e97abd1",
      "root_id": null,
      "parent_id": null,
      "provider": "agy",
      "host": "desktop-win",
      "pid_namespace": "windows:8f1c9a02",
      "pid": 18420,
      "cwd_name": "harness-watch",
      "state": "delegating",
      "stale": false,
      "active_tool": null,
      "active_subagents": 1,
      "updated_at": "2026-12-22T08:17:00.500Z"
    }
  ]
}
```

**2) Delta 事件族**（均携带 `schema_version`、`seq`、`timestamp`、`global_state`、`global_stale`、`primary_node_id`）：
- `node.updated`：`{ "node": AgentNode, "prev_state": "thinking" }`
- `subagent.spawned`：`{ "root_id": "...", "parent_id": null, "child": AgentNode }`（`parent_id` 为可空，仅在有直接父证据时填充）
- `subagent.finished`：`{ "root_id": "...", "parent_id": null, "child_id": "...", "ok": true }`（`parent_id` 同上可空）
- `attention.required`：`{ "node_id": "...", "reason": "approval" | "user_input" }`
- `node.removed`：`{ "node_id": "...", "reason": "process_exited" | "stale_timeout" | "session_ended" }`

### 3.5 Hub 端口发现文件（`~/.harness-watch/hub.json`）
由 Hub 通过“写临时文件 + 原子重命名”更新（Unix 权限 `0600`）：
```json
{
  "schema_version": 1,
  "protocol_version": 1,
  "binary_version": "0.1.0",
  "instance_id": "f4c9a1e0-8b2d-4e3a-9c71-2a5b6c7d8e9f",
  "pid": 24100,
  "host": "127.0.0.1",
  "port": 49152,
  "started_at": "2026-12-22T08:15:00.000Z"
}
```

---

## 4. OS 平台抽象层（`hwatch-platform`）

所有平台相关实现隔离在 `crates/hwatch-platform/src/platform/{windows,linux,macos}.rs`，另在 `mock.rs` 提供测试替身。向上仅暴露以下 5 个稳定 Trait：

```rust
pub enum ProcessLiveness {
    /// 已确认进程存活（且若提供 expected_start_ms 则匹配）
    Alive,
    /// 已确认同命名空间本地进程已退出或 PID 已被新进程复用
    Exited,
    /// 无法确认（如跨容器/WSL 进程命名空间或权限不足），禁止据此触发 process_exited
    Unknown,
}

pub trait ProcessInspector: Send + Sync {
    /// 返回当前平台独立的进程命名空间标识（如 `windows:<machine-guid>`、`linux:<boot-id>:<pid-ns-inode>`、`macos:<boot-uuid>`）
    /// 用于区分宿主机与 WSL/容器，避免同名主机间误判 PID 归属
    fn pid_namespace_id(&self) -> String;
    /// 检查同命名空间本地进程存活态；若提供 expected_start_ms 则校验防 PID 复用误判
    fn check_liveness(&self, pid: u32, expected_start_ms: Option<u64>) -> ProcessLiveness;
    /// 查询当前进程或指定 PID 的基础信息（含父进程 PID 与启动时间戳）
    fn inspect(&self, pid: u32) -> Option<ProcessInfo>;
    /// 获取当前进程及祖先链，供 shim 反查所属 Harness 进程 PID
    fn current_ancestry(&self, max_depth: usize) -> Vec<ProcessInfo>;
}

pub trait PathsProvider: Send + Sync {
    /// ~/.harness-watch/ 数据目录
    fn data_dir(&self) -> PathBuf;
    /// ~/.harness-watch/bin/ 公共探针目录（脱离单一上层应用安装路径，且无空格）
    fn shared_bin_dir(&self) -> PathBuf;
    /// ~/.harness-watch/hub.json 路径
    fn hub_registry_path(&self) -> PathBuf;
    /// ~/.harness-watch/chains.json 路径（保存原 statusLine 命令与 profile 映射）
    fn chains_config_path(&self) -> PathBuf;
    /// ~/.harness-watch/install-state.json 路径（记录已纳管 Harness 与自动修复状态）
    fn install_state_path(&self) -> PathBuf;
    /// ~/.harness-watch/hub.lock 单实例锁路径
    fn daemon_lock_path(&self) -> PathBuf;
    /// 解析特定 Harness 的配置根目录（如 agy 的 ~/.gemini，兼容环境变量覆盖）
    fn harness_config_dir(&self, provider: &str) -> Option<PathBuf>;
    /// 当前宿主机/容器展示名称（仅用于显示与节点 ID，不用于进程命名空间判定）
    fn host_name(&self) -> String;
}

pub trait HookCommandBuilder: Send + Sync {
    /// 生成可安全写入宿主 JSON 配置的命令字符串（Windows 下严禁含双引号）
    fn build_command(&self, executable: &Path, args: &[&str]) -> Result<String, PlatformError>;
    /// 生成链式透传命令：仅传无空格的 chain_profile_id，原命令由 shim 从 chains.json 读取
    fn build_chained_statusline_command(
        &self,
        hwatch_bin: &Path,
        provider: &str,
        chain_profile_id: &str,
    ) -> Result<String, PlatformError>;
}

pub trait DaemonHost: Send + Sync {
    /// 获取单实例独占文件锁（已存在活跃实例时返回 AlreadyRunning）
    fn acquire_singleton_lock(&self, lock_path: &Path) -> Result<Box<dyn SingletonGuard>, PlatformError>;
    /// 后台分离拉起守护进程（Windows DETACHED_PROCESS / CREATE_NO_WINDOW；Unix setsid）
    fn spawn_detached(&self, executable: &Path, args: &[&str]) -> Result<u32, PlatformError>;
    /// 等待优雅退出信号（Windows Ctrl+C / CTRL_BREAK；Unix SIGINT / SIGTERM）
    fn install_shutdown_signal(&self) -> Result<ShutdownReceiver, PlatformError>;
}

pub trait LocalTransport: Send + Sync {
    /// 本地默认监听端点（127.0.0.1:<port>，天然支持 WSL/容器端口转发）
    fn default_bind_addr(&self) -> TransportEndpoint;
    /// 预留命名管道 / Unix Domain Socket 扩展点
    fn supports_ipc(&self) -> bool;
}
```

### 4.1 关键平台实现与 Windows 硬坑规避
- **Windows 零双引号命令规则（实测自本机 `agy 1.6.1`）**：
  - `agy.exe` 通过 `cmd /c` 调用外部命令，Go `syscall.EscapeArg` 会把 `"` 转义为 `\"` 并被 `cmd.exe` 原样传给子进程，导致含双引号的命令必然失败。
  - **对策**：`WindowsHookCommandBuilder` 禁止在输出命令中出现 `"`；`hwatch install` 建议将或检测 `hwatch.exe` 位于无空格路径（如 `%USERPROFILE%\.harness-watch\bin\hwatch.exe`），若路径含空格则优先转换 Windows 8.3 短路径（`GetShortPathNameW`），若短路径不可用则显式报错提示用户复制到无空格路径，绝不悄悄生成带双引号的损坏命令。
- **Windows stdin 不关闭与 UTF-8 BOM 防护**：
  - `hwatch shim` 读取 stdin 时使用带超时保护的异步/线程读取（默认上限 `200ms`，避免上游 runner 不关闭 stdin 导致挂死），解析 JSON 前自动剥离可选 UTF-8 BOM（`\u{feff}`）。
- **Windows 进程探测**：使用 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess` + `GetProcessTimes`（获取创建时间防 PID 复用）。
- **Linux 进程探测**：读取 `/proc/<pid>/stat`（校验进程状态非 `Z` 僵尸态并提取启动 ticks）；macOS 预留 `kill(pid, 0)` + `proc_pidinfo` 实现位。

---

## 5. 多 Harness 适配层（`hwatch-connectors`）与 `agy` 实测规格

### 5.1 `HarnessConnector` Trait
```rust
pub trait HarnessConnector: Send + Sync {
    fn provider_id(&self) -> &'static str;
    fn detect_environment(&self, paths: &dyn PathsProvider) -> EnvironmentReport;
    fn parse_statusline(&self, raw_json: &str, ctx: &ParseContext) -> Result<Vec<NormalizedSignal>, ConnectorError>;
    fn parse_hook(&self, event_hint: Option<&str>, raw_json: &str, ctx: &ParseContext) -> Result<Vec<NormalizedSignal>, ConnectorError>;
    fn map_tool_category(&self, tool_name: &str) -> ToolCategory;
    fn build_install_plan(
        &self,
        paths: &dyn PathsProvider,
        cmd_builder: &dyn HookCommandBuilder,
        hwatch_bin: &Path,
        opts: &InstallOptions,
    ) -> Result<InstallPlan, ConnectorError>;
}
```
新增 `codex`、`claude-code`、`opencode` 时只需新增实现并注册到 `ConnectorRegistry`，**零改动 `hwatch-core` 与 `hwatch-hub`**。

### 5.2 `agy` 1.6.1 适配器规格（基于本机实测）

#### 配置路径分层（兼容 `ANTIGRAVITY_GEMINI_DIR` 覆盖）
| 文件 | 用途 | `hwatch install agy` 策略 |
|---|---|---|
| `~/.gemini/config/hooks.json` | 全局 Hooks（含用户既有 `fastsh-enforce` 等） | **顶层键级合并**：仅增删 `"harness-watch"` 顶层键，严禁覆写其他键 |
| `~/.gemini/antigravity-cli/settings.json` | CLI 专属配置（含 `statusLine` 对象） | **默认自动链式接管与卸载还原**：检测到已有 `statusLine.command`（如 `usage-monitor`）时，自动存入 `chains.json` 并写入无引号 `--chain-profile` 串接；`--uninstall` 时自动还原原命令；已纳管状态下由 daemon 自动巡检并在被第三方插件改写时自动修复接管 |

#### Hooks 接入与命名契约
- `agy` Hooks `stdin`/`stdout` 为 **camelCase**（protojson 严格校验，未知输出键会触发反序列化报错）。
- **只读输出铁律**：`hwatch shim agy hook` 无论成功与否，stdout 仅输出 `{}` 并 `exit 0`（绝不返回 `decision` 字段）。
- **默认注册事件（保守 State-Only，避免触碰 `PreToolUse`）**：
  - `SessionStart` → `session_started`（若负载携带 `rootConversationId` 且不等于 `conversationId`，记录 `root_session_id = rootConversationId`；仅在协议提供直接父会话证据时才填 `parent_session_id`，首期 `agy` 明确表达为根归属两级拓扑）
  - `PreInvocation` → `turn_started`（转入 `thinking`，同样支持通过 `rootConversationId` 补建根归属）
  - `PostToolUse`（matcher `*`）→ `tool_finished`（按工具名分类；**不凭工具名猜测子代理 `child_id`**，子代理节点身份以子会话自身 Hook 的 `conversationId`/`rootConversationId` 为准）
  - `PostInvocation` → 回合中间态同步
  - `Stop` → `turn_finished`（传递完整 `terminationReason`、`has_error`（由 `error` 字段归一化）、`fullyIdle`、`continuationActive` 与 `executionNum`，由核心引擎按统一规则判定归约目标）
- **`PreToolUse` 处理策略**：默认**不注册**，彻底避免与 `agy` 原生 `ask_permission` 菜单及用户既有 `PreToolUse` Hook（如 `fastsh-enforce`）产生任何潜在交互风险；仅在用户显式启用 `--enable-pre-tool-use` 时作为纯只读观测选项开启（仍严格输出 `{}`）。

#### `statusLine` 接入与字段映射
- `agy` `statusLine` `stdin` 为 **snake_case**，有连续失败熔断器（约 30 次），必须 100% Fail-Open `exit 0`。
- 字段解析（容忍未知键，兼容 `agy` 官方文档与本机 `1.6.1` 实测键名）：
  - 会话标识：`conversation_id` 优先，缺省回退 `session_id`；**若两者均为空或缺失（如首次会话尚未建立），直接跳过上报**，避免多个启动中的 CLI 实例合并为同一个空 ID 节点。
  - 等待人工审批：`tool_confirmation_pending == true || waiting_for_approval == true` → 映射为 `waiting_for_approval = true`（注意：`pending_input_count` 表示用户已排队的后续输入消息，**不是等待审批**，仅作元数据保留，不触发 `needs_attention`）。
  - 活跃状态：`agent_state` 映射明确覆盖官方与实测值：`tool_use` → `tool_use`（默认跳过 `PreToolUse` 时，由此快照识别工具执行中）；`working` / `running` / `streaming` / `thinking` → `thinking`；`idle` → `idle`；`waiting` 仅在伴随审批确认标记时标为 `needs_attention`，否则保持当前态不凭空猜测。
  - 子代理计数：`subagents` 数组非终态条目数 → `reported_subagent_count`（用于支撑父节点 `delegating` 判定，但不伪造无稳定 ID 的子代理节点）。
  - 无双引号链式透传模式：`hwatch install agy --chain-existing` 将既有 `statusLine.command`（如含空格的 `usage-monitor` 命令）写入 `~/.harness-watch/chains.json` 并分配无空格 profile ID（如 `agy-default`），随后在 `settings.json` 写入无引号命令 `hwatch.exe shim agy statusline --chain-profile agy-default`。shim 运行时缓存 stdin 字节，一方面异步短超时（`<= 50ms`）投递脱敏信号给 Hub，另一方面从 `chains.json` 读取原命令并透传 stdin/stdout。

#### `agy` 工具分类映射（`map_tool_category`）
| `ToolCategory` | 匹配的 `agy` 工具名示例 |
|---|---|
| `read` | `read_file`, `read_resource`, `list_resources` |
| `edit` | `write_file`, `edit_file` |
| `shell` | `run_command`, `fastsh` (`run`, `run_batch`, `session`) |
| `search` | `search_web`, `grep`, `find_by_name`, `gemini_search_docs` |
| `subagent` | `invoke_subagent`, `manage_subagents`, `send_message`, `swarm`, `run_workflow` |
| `other` | 其他未匹配工具与 MCP 工具 |

---

## 6. 核心引擎设计（`hwatch-core`）

核心引擎采用单一确定性纯归约函数 `Engine::apply(signal, now) -> Vec<WatchEvent>`，所有时间均由外部注入（`Instant`/`u64` ms），无隐藏全局状态。

### 6.1 有限状态机（FSM）转移规则

```mermaid
stateDiagram-v2
    [*] --> idle : session_started
    idle --> thinking : turn_started / status(thinking)
    thinking --> tool_use : tool_started / status(tool_use)
    tool_use --> thinking : tool_finished(ok)
    tool_use --> error : tool_finished(err)
    thinking --> delegating : turn_idle && active_subagents > 0
    tool_use --> delegating : tool_finished && active_subagents > 0
    delegating --> thinking : turn_started
    delegating --> done : all subagents finished && root_confirmed_done
    delegating --> idle : all subagents finished && !root_confirmed_done
    thinking --> done : Stop(is_confirmed_done)
    thinking --> error : Stop(ERROR || has_error)
    any --> needs_attention : approval confirmed (新鲜度与同毫秒校验通过后立即抢占)
    needs_attention --> thinking : turn_started / approval cleared
    needs_attention --> tool_use : tool_started / tool_finished
    done --> idle : done_hold_ms 到期 (默认 5000ms)
    any --> idle : Stop(USER_CANCELED / 非错误预算耗尽)
```

**`Stop` 终态统一映射规则与回合生命周期**（定义统一完成谓词 `is_confirmed_done = (reason == NO_TOOL_CALL) && fully_idle && !continuation_active && !has_error`）：
- **新回合重置**：每当收到 `turn_started`（如 `PreInvocation`），立即递增节点内部 `turn_epoch`，重置 `root_confirmed_done = false` 与 `last_execution_num = None`，彻底隔离上一回合的完成凭据与重试序号。
- `reason == ERROR || has_error` → `error`（并清除 `root_confirmed_done`）。
- `reason == USER_CANCELED` → `idle`（并清除 `root_confirmed_done`）。
- `is_confirmed_done == true` → 若仍有活跃子代理则记录 `root_confirmed_done = true` 并转 `delegating`（待子代理全部结束后转 `done`），否则直接转 `done`。
- `continuation_active == true || !fully_idle`（回合未完全静止）→ 保持 `thinking`（或 `delegating`），不提前宣告 `done`。
- 其他非正常终止原因（如预算/步数耗尽且 `!has_error`）→ `root_confirmed_done = false`，若无活跃子代理则转 `idle`（不伪造 `done`）。

**子代理身份对账与乱序/孤儿容错**：
- **双轨计数（绝不伪造 `child_id`）**：
  - 具名子代理集合 `confirmed_children: HashSet<NodeId>`：仅由子会话自身 Hook（携带 `conversationId` + `rootConversationId`）建立与移除（首期按根会话归属聚合，不虚构中间层 `parent_id`）；
  - 外部上报计数 `reported_subagent_count: u32`：由根会话 `statusLine.subagents` 更新；
  - 根会话对外暴露 `active_subagents = max(confirmed_children.len(), reported_subagent_count)`；当 `active_subagents > 0` 且根会话无活跃推理/工具时归约为 `delegating`。
- 未收到 `session_started` 却先收到 `turn_started` / `tool_finished` / `status_snapshot`：自动按 `(provider, host, session_id)` 懒创建节点。
- 孤儿 `subagent_finished`（未知 `child_id`）：直接忽略，**严禁扣减**其他已证实的活跃子代理。

### 6.2 双源冲突消解策略（Hooks vs `statusLine`）
`agy` 同时存在瞬时精确的 **Hooks** 与事件驱动的 **`statusLine`**，消解按严格顺序执行：
1. **新鲜度、同回合序号与同毫秒决胜门控（最优先）**：
   - 每个节点记录 `last_observed_at_ms`、`last_source`、`last_hook_at_ms`、`turn_epoch` 与当前回合的 `last_execution_num`（每次 `turn_started` 清零为 `None`）。
   - 若新信号 `observed_at_ms < node.last_observed_at_ms`：直接丢弃，**绝不参与抢占或状态回退**。
   - **`execution_num` 仅限同回合比较**：仅当信号与节点处于同一已确认回合（未经历新 `turn_started`）且 `last_execution_num` 已存在时，才丢弃 `execution_num < last_execution_num` 的旧重试；新回合的 `Stop(0)` 或无回合界定的信号绝不因上一回合的高 `execution_num` 被误丢弃，统一按 `observed_at_ms` 与来源优先级仲裁。
   - **同毫秒决胜（`observed_at_ms == node.last_observed_at_ms`）**：当 `last_source == SignalSource::Hook` 且新信号为 `SignalSource::Statusline` 时，**Hook 严格优先于 `statusLine`**，该同毫秒快照被忽略（防止同毫秒迟到的旧审批快照将刚结束的 `Stop`/`done` 拉回 `needs_attention`）。
2. **审批态即时抢占**：通过门控校验后，若 `statusLine` 携带明确的审批确认标记（`waiting_for_approval == true`），立即抢占进入 `needs_attention`（因为默认不注册 `PreToolUse`，`statusLine` 是审批态主证据源）。
3. **Hook 权威窗口（`hook_priority_window_ms = 2000ms`）与 `done` 驻留协同（`done_hold_ms = 5000ms`）**：
   - 在 Hook 推进状态后的 `2000ms` 内，`statusLine` 不得将刚确立的 Hook 状态回退为旧态；
   - 当节点处于 `done` 且未满 `done_hold_ms`（`5000ms`）时，`statusLine` 上报的 `idle` **不得提前清除 `done`**，只有新的正向活动证据（`turn_started`、`thinking`、`tool_use`、更新时间戳的审批）才可提前打断 `done`。
4. **跨窗口对齐**：超过保护窗口后，允许较新的 `statusLine` 纠正遗漏的 Hook（例如用户按 `Esc` 中断未触发 `Stop` 时，由更新的 `statusLine(idle)` 反映回 `idle`）。
5. **遥测隔离**：纯元数据字段（`context_used_pct`、`quota`、`cost`、`pending_input_count`）只附着更新，不触发 FSM 状态跃迁。

### 6.3 多会话全局仲裁（Global State Arbiter）
仲裁分两层执行，防止已过期节点掩盖当前实时活跃会话：
1. **第一层（新鲜度分层）**：所有 `stale == false` 的实时节点**整体优先于** `stale == true` 的过期节点。仅当全部节点均已过期时，才在过期节点集合中仲裁，并在事件中置 `global_stale = true`。
2. **第二层（状态优先级，支持配置覆盖）**：
```text
needs_attention > error > tool_use > delegating > thinking > done > idle
```
当同层存在多个相同最高优先级节点时，按最近活跃时间戳（`updated_at` 降序）选出 `primary_node_id`，确保上层桌宠/状态栏行为稳定且可预测。

### 6.4 状态防抖与最小驻留（Debounce & Min-Hold）
- 面向视觉输出的视图层维护 `min_hold_ms`（默认 `1200ms`）：普通状态（`thinking` ↔ `tool_use` ↔ `delegating`）在未满 `min_hold_ms` 时暂缓向外广播抖动，到期后再收敛到最新真实状态。
- **即时抢占白名单**：通过新鲜度与同毫秒门控校验的 `needs_attention` 与 `error` **立即穿透** `min_hold_ms`，零延迟广播。
- `done` 状态保持 `done_hold_ms = 5000ms` 后自动衰减回 `idle`（若期间有新回合开始则立即切回 `thinking`）。

### 6.5 看门狗与僵尸回收（Reconciler）
Hub 后台定时器每 `5s` 驱动一次 `Engine::reconcile(now, inspector)`，严格区分**已证实退出**与**观测过期**：
1. **同进程命名空间存活检查**：从 `inspector.pid_namespace_id()` 获取本地进程命名空间 ID；**仅当 `node.pid_namespace.as_deref() == Some(local_pid_ns)` 且携带 `pid` 时**，调用 `ProcessInspector::check_liveness(pid, process_start_ms)`：
   - 返回 `ProcessLiveness::Exited` → 已证实退出，立即发出 `node.removed (process_exited)` 并清理其挂靠的子代理节点；
   - `pid_namespace` 不匹配/缺失（如 WSL 沿用 Windows 主机名转发而来的事件）或返回 `ProcessLiveness::Unknown` → **跳过本地 PID 回收，绝不误杀活跃节点**，转入下方观测过期逻辑。
2. **观测过期标记（不伪造 `idle`）**：
   - 因 `statusLine` 仅在状态变化时触发（无周期心跳保证），长耗时工具或等待审批超过阈值时不能改写为 `idle`；
   - 节点超过 `stale_after_ms`（活跃态默认 `120s`，`needs_attention`/`error` 默认 `300s`）未收到任何新信号时，保持其最后证实的 `state` 不变，仅置 `stale = true` 并广播 `node.updated`；一旦收到新信号立即恢复 `stale = false`。
3. **长期失联清理**：
   - `idle` 节点或已标记 `stale = true` 且无法确认本地进程存活的远端/失联节点，超过 `remove_after_ms`（默认 `1800s`）无任何信号 → 发出 `node.removed (stale_timeout)`。

---

## 7. 本地 Hub（`hwatch-hub`）与 CLI（`hwatch-cli`）

### 7.1 `hwatch-hub` HTTP / WS / SSE 端点与托管客户端（`WatchClient`）
默认仅监听 `127.0.0.1:0`（支持 `--port` 指定固定端口，方便 WSL / 容器端口转发汇聚）：
- `GET /healthz`：健康检查，返回 `protocol_version`、`binary_version`、`instance_id`、`uptime_ms`、`node_count`、`subscriber_count`。
- `POST /v1/events`：接收 `NormalizedSignal` JSON，立即归约并广播 Delta，返回 `202 Accepted`。
- `GET /v1/snapshot`：一次性拉取当前 `snapshot` JSON（供 `hwatch status` 使用）。
- `GET /v1/ws`：WebSocket 长连接，连接即推 `snapshot`，随后实时推送 Delta。
- `GET /v1/stream`：SSE（`text/event-stream`）长连接，同上 Snapshot + Delta（便于轻量前端/Tauri 直接 `EventSource` 订阅）。

#### 多应用零感知共存与生命周期策略
- **统一托管客户端（`WatchClient::connect()`）**：上层 Rust 应用仅需调用 `connect()` 订阅事件流，无需关心端口、单实例锁或多应用共存：
  1. 先读取 `~/.harness-watch/hub.json` 并探活 `/healthz`；若 `protocol_version` 兼容则直接复用现有 Hub。
  2. 若无活跃 Hub，自动以脱离父进程方式拉起公共路径 `~/.harness-watch/bin/hwatch daemon`（靠 `hub.lock` 保证并发启动仅存活一个实例）。
  3. Hub 异常断开时，`WatchClient` 内部自动退避重连并在必要时重新拉起 Hub，向调用方重新推送一次 `snapshot`。
- **公共探针落位**：`hwatch install` 与托管启动统一将探针落位至 `~/.harness-watch/bin/hwatch(.exe)`，既满足 Windows 零双引号路径要求，又避免卸载单一上层应用导致其他应用失联。
- **无订阅者自动退场**：Hub 维护活跃订阅连接计数；当所有上层客户端均断开后，进入可配置宽限期（默认 `60s`，支持 `--keep-alive` 禁用），到期仍无新订阅者时优雅退出释放资源。
- **`statusLine` 漂移自愈（仅对已纳管 Harness 生效）**：
  - 当 `~/.harness-watch/install-state.json` 标记某 Harness（如 `agy`）已纳管时，Hub 启动及周期巡检 `settings.json`；
  - 若 `statusLine.command` 已被第三方插件改写为非 `hwatch` 命令，自动将新命令备份进 `chains.json` 并原子写回 `hwatch ... --chain-profile <id>` 完成无损串接修复；
  - 若发现已是 `hwatch` 自身则幂等跳过（防套娃）；
  - **防死循环熔断器**：若 `60s` 内连续触发超过 `3` 次自动修复，立即熔断暂停自动覆写并输出告警日志，避免与抢写配置的外部插件死循环冲突。

### 7.2 `hwatch-cli` 子命令规划
| 子命令 | 职责 |
|---|---|
| `hwatch daemon [--foreground] [--port <N>] [--keep-alive]` | 启动共享本地 Hub，获取单实例锁、原子写入 `hub.json`，执行无订阅者退出与 `statusLine` 自愈 |
| `hwatch ensure-daemon [--json]` | 幂等确保共享 Hub 在运行并输出连接地址（供非 Rust 上层应用调用） |
| `hwatch watch [--json]` | 订阅 Hub 事件流，实时打印标准状态与主/子代理树（支持 NDJSON 管道输出） |
| `hwatch status [--json]` | 查询当前 `snapshot` 与全局状态，Hub 未启动时明确提示 |
| `hwatch shim <provider> hook [event]` | 极速读取 stdin → 脱敏归一 → `<=50ms` 投递 Hub → 输出 `{}` 并 `exit 0` |
| `hwatch shim <provider> statusline [--chain-profile <id>]` | 极速读取 stdin → `<=50ms` 投递 Hub → 按 `chains.json` 透传原状态栏 stdout 并 `exit 0` |
| `hwatch install <provider> [--dry-run] [--uninstall] [--enable-pre-tool-use]` | 落位公共探针、非破坏性合并 Hooks、默认自动链式接管既有 `statusLine`（卸载时自动还原） |

---

## 8. 阶段实施路线与已确认设计决策

- **Phase 1**：实现 `hwatch-protocol`、`hwatch-platform`（Windows + Linux 完整实现 + macOS stub + Mock）、`hwatch-core`（含全量确定性单测）与 `hwatch-hub`（HTTP/WS/SSE + `hub.json` + `WatchClient` + 无订阅者退场 + 漂移自愈接口）。
- **Phase 2**：实现 `hwatch-connectors`（`agy` 适配器）、`hwatch-cli` 全部子命令，并在本机跑通真实 `agy` 会话（含子代理派发）→ `hwatch watch` 端到端联调。

### 已确认设计决策（Phase 0 定案）
1. **项目定位与多应用共存**：以 Rust 基础库为核心 + 极薄 `hwatch` CLI（兼作探针与共享 daemon）；通过 `WatchClient` 统一自动发现/拉起/重连、`~/.harness-watch/bin/hwatch` 公共探针、协议兼容复用与无订阅者自动退场，让上层应用零感知多实例。
2. **`agy` Hooks 策略**：默认跳过 `PreToolUse`（仅注册 `SessionStart`、`PreInvocation`、`PostToolUse`、`PostInvocation`、`Stop`），保留 `--enable-pre-tool-use` 可选开关。
3. **`statusLine` 共存与自愈**：默认自动链式接管既有 `statusLine`（存入 `chains.json` + `--chain-profile` 零双引号），卸载自动还原；已纳管状态下由 daemon 自动巡检并在被第三方插件改写时自动修复接管（带防套娃与 60s/3次 熔断保护）。
4. **Windows 安装路径**：统一落位至无空格公共路径 `~/.harness-watch/bin/hwatch.exe`（异常时回退 8.3 短路径检查），严守 `agy` Windows 零双引号约束。
