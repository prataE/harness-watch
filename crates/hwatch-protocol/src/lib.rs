//! Versioned wire types. Millisecond timestamps use the Unix epoch.
//! Display timestamps (updated_at, timestamp, started_at) are RFC 3339 UTC strings.
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentState {
    Idle,
    Thinking,
    ToolUse,
    Delegating,
    NeedsAttention,
    Done,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCategory {
    Read,
    Edit,
    Shell,
    Search,
    Subagent,
    Other,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SignalSource {
    Hook,
    Statusline,
    Reconciler,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnEndReason {
    NoToolCall,
    Error,
    UserCanceled,
    BudgetExhausted,
    StepLimit,
    Other,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AttentionReason {
    Approval,
    UserInput,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RemovalReason {
    ProcessExited,
    StaleTimeout,
    SessionEnded,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedSignal {
    pub schema_version: u32,
    pub provider: String,
    pub source: SignalSource,
    pub host: String,
    pub pid_namespace: Option<String>,
    pub session_id: String,
    pub root_session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub pid: Option<u32>,
    /// Opaque creation token, comparable only for the same PID and namespace.
    pub process_start_id: Option<u64>,
    pub cwd_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub observed_at_ms: u64,
    pub execution_num: Option<u64>,
    pub kind: NormalizedSignalKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NormalizedSignalKind {
    SessionStarted,
    TurnStarted,
    ToolStarted {
        tool_name: String,
        tool_category: ToolCategory,
    },
    ToolFinished {
        tool_name: String,
        tool_category: ToolCategory,
        ok: bool,
    },
    TurnFinished {
        reason: TurnEndReason,
        has_error: bool,
        fully_idle: bool,
        continuation_active: bool,
    },
    SubagentSpawned {
        child_id: String,
        role_hint: Option<String>,
    },
    SubagentFinished {
        child_id: String,
        ok: bool,
    },
    SubagentsCleared,
    AttentionRequired {
        reason: AttentionReason,
    },
    StatusSnapshot {
        raw_state: Option<AgentState>,
        waiting_for_approval: bool,
        pending_input_count: u32,
        reported_subagent_count: u32,
        context_used_pct: Option<f32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTool {
    pub name: String,
    pub category: ToolCategory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNode {
    pub id: String,
    pub root_id: Option<String>,
    /// Only a directly observed parent, never inferred from root_id.
    pub parent_id: Option<String>,
    pub provider: String,
    pub host: String,
    pub pid_namespace: Option<String>,
    pub pid: Option<u32>,
    pub cwd_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: AgentState,
    pub stale: bool,
    pub active_tool: Option<ActiveTool>,
    pub active_subagents: u32,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchEvent {
    pub schema_version: u32,
    pub seq: u64,
    pub timestamp: String,
    pub global_state: AgentState,
    pub global_stale: bool,
    pub primary_node_id: Option<String>,
    #[serde(flatten)]
    pub kind: WatchEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
#[non_exhaustive]
pub enum WatchEventKind {
    #[serde(rename = "snapshot")]
    Snapshot { nodes: Vec<AgentNode> },
    #[serde(rename = "node.updated")]
    NodeUpdated {
        node: AgentNode,
        prev_state: AgentState,
    },
    #[serde(rename = "subagent.spawned")]
    SubagentSpawned {
        root_id: String,
        parent_id: Option<String>,
        child: AgentNode,
    },
    #[serde(rename = "subagent.finished")]
    SubagentFinished {
        root_id: String,
        parent_id: Option<String>,
        child_id: String,
        ok: bool,
    },
    #[serde(rename = "attention.required")]
    AttentionRequired {
        node_id: String,
        reason: AttentionReason,
    },
    #[serde(rename = "node.removed")]
    NodeRemoved {
        node_id: String,
        reason: RemovalReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubRegistry {
    pub schema_version: u32,
    pub protocol_version: u32,
    pub binary_version: String,
    pub instance_id: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_namespace: Option<String>,
    pub host: String,
    pub port: u16,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub protocol_version: u32,
    pub binary_version: String,
    pub instance_id: String,
    pub uptime_ms: u64,
    pub node_count: usize,
    pub subscriber_count: usize,
}
