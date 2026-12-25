use super::*;
use hwatch_protocol::{
    AgentState, NormalizedSignalKind as Kind, SCHEMA_VERSION, SignalSource, TurnEndReason,
};
use serde_json::Value;

pub struct Agy;
fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}
fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}
fn signal(
    v: &Value,
    id: &str,
    ctx: &ParseContext,
    source: SignalSource,
    kind: Kind,
) -> NormalizedSignal {
    NormalizedSignal {
        schema_version: SCHEMA_VERSION,
        provider: "agy".into(),
        source,
        model: match source {
            SignalSource::Hook => text(&v["modelName"]),
            SignalSource::Statusline => {
                text(&v["model"]["id"]).or_else(|| text(&v["model"]["display_name"]))
            }
            _ => None,
        }
        .map(str::to_owned),
        host: ctx.host.clone(),
        pid_namespace: ctx.pid_namespace.clone(),
        session_id: id.into(),
        root_session_id: text(&v["rootConversationId"])
            .filter(|r| *r != id)
            .map(str::to_owned),
        parent_session_id: None,
        pid: ctx.process.as_ref().map(|p| p.pid),
        process_start_id: ctx.process.as_ref().and_then(|p| p.process_start_id),
        cwd_name: text(&v["cwd"])
            .and_then(|s| s.rsplit(['/', '\\']).find(|part| !part.is_empty()))
            .filter(|s| !s.ends_with(':'))
            .map(str::to_owned),
        observed_at_ms: ctx.observed_at_ms,
        execution_num: number(&v["executionNum"]),
        kind,
    }
}

fn spawned_id(result: &Value) -> Option<String> {
    // agy prefixes the JSON object with a human-readable success message.
    if let Some(message) = result.as_str() {
        let start = message.find('{')?;
        let object = serde_json::Deserializer::from_str(&message[start..])
            .into_iter::<Value>()
            .next()?
            .ok()?;
        return text(&object["conversationId"]).map(str::to_owned);
    }
    text(&result["conversationId"]).map(str::to_owned)
}

fn child_signals(v: &Value, mut emit: impl FnMut(Kind)) {
    let call = &v["toolCall"];
    let args = &call["args"];
    match text(&call["name"]) {
        Some("invoke_subagent") => {
            if let Some(child_id) = spawned_id(&v["result"]) {
                emit(Kind::SubagentSpawned {
                    child_id,
                    role_hint: text(&args["Role"]).map(str::to_owned),
                });
            }
        }
        Some("manage_subagents") => match text(&args["Action"]) {
            Some("kill") => {
                for child_id in args["ConversationIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(text)
                {
                    emit(Kind::SubagentFinished {
                        child_id: child_id.into(),
                        ok: true,
                    });
                }
            }
            Some("kill_all") => emit(Kind::SubagentsCleared),
            _ => {}
        },
        _ => {}
    }
}

impl HarnessConnector for Agy {
    fn provider_id(&self) -> &'static str {
        "agy"
    }
    fn map_tool_category(&self, name: &str) -> ToolCategory {
        match name {
            "read_file" | "read_resource" | "list_resources" => ToolCategory::Read,
            "write_file" | "edit_file" => ToolCategory::Edit,
            "run_command"
            | "fastsh"
            | "fastsh.run"
            | "fastsh.run_batch"
            | "fastsh.session"
            | "mcp__fastsh__run"
            | "mcp__fastsh__run_batch"
            | "mcp__fastsh__session" => ToolCategory::Shell,
            "search_web" | "grep" | "find_by_name" | "gemini_search_docs" => ToolCategory::Search,
            "invoke_subagent" | "manage_subagents" | "send_message" | "swarm" | "run_workflow" => {
                ToolCategory::Subagent
            }
            _ => ToolCategory::Other,
        }
    }
    fn parse_hook(
        &self,
        hint: Option<&str>,
        raw: &str,
        ctx: &ParseContext,
    ) -> io::Result<Vec<NormalizedSignal>> {
        let v: Value = serde_json::from_str(raw)?;
        let Some(id) = text(&v["conversationId"]) else {
            return Ok(vec![]);
        };
        let event = hint
            .or_else(|| text(&v["hookEventName"]))
            .unwrap_or_default();
        let has_error = match &v["error"] {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        let kind = match event {
            "SessionStart" => Kind::SessionStarted,
            "PreInvocation" => Kind::TurnStarted,
            "PostToolUse" | "PreToolUse" => {
                let Some(name) = text(&v["toolCall"]["name"]) else {
                    return Ok(vec![]);
                };
                let tool_category = self.map_tool_category(name);
                let tool_name = name.to_owned();
                if event == "PreToolUse" {
                    Kind::ToolStarted {
                        tool_name,
                        tool_category,
                    }
                } else {
                    Kind::ToolFinished {
                        tool_name,
                        tool_category,
                        ok: !has_error,
                    }
                }
            }
            "PostInvocation" => Kind::TurnFinished {
                reason: TurnEndReason::Other,
                has_error: false,
                fully_idle: false,
                continuation_active: true,
            },
            "Stop" => Kind::TurnFinished {
                reason: match v["terminationReason"].as_str().unwrap_or_default() {
                    "NO_TOOL_CALL" => TurnEndReason::NoToolCall,
                    "ERROR" => TurnEndReason::Error,
                    "USER_CANCELED" => TurnEndReason::UserCanceled,
                    "MAX_TOKEN_BUDGET_EXCEEDED" | "BUDGET_EXHAUSTED" => {
                        TurnEndReason::BudgetExhausted
                    }
                    "MAX_INVOCATIONS" | "MAX_FORCED_INVOCATIONS" | "STEP_LIMIT" => {
                        TurnEndReason::StepLimit
                    }
                    _ => TurnEndReason::Other,
                },
                has_error,
                fully_idle: v["fullyIdle"] == true,
                continuation_active: v["continuationActive"] == true,
            },
            _ => return Ok(vec![]),
        };
        let hook = |kind| signal(&v, id, ctx, SignalSource::Hook, kind);
        let mut signals = vec![hook(kind)];
        if event == "PostToolUse" && !has_error {
            child_signals(&v, |kind| signals.push(hook(kind)));
        }
        Ok(signals)
    }
    fn parse_statusline(&self, raw: &str, ctx: &ParseContext) -> io::Result<Vec<NormalizedSignal>> {
        let v: Value = serde_json::from_str(raw)?;
        let Some(id) = text(&v["conversation_id"]).or_else(|| text(&v["session_id"])) else {
            return Ok(vec![]);
        };
        let waiting_for_approval =
            v["tool_confirmation_pending"] == true || v["waiting_for_approval"] == true;
        let raw_state = match text(&v["agent_state"]) {
            Some("tool_use") => Some(AgentState::ToolUse),
            Some("thinking" | "working" | "running" | "streaming") => Some(AgentState::Thinking),
            Some("idle") => Some(AgentState::Idle),
            Some("waiting") if waiting_for_approval => Some(AgentState::NeedsAttention),
            _ => None,
        };
        let reported_subagent_count = v["subagents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| text(&s["state"]).or_else(|| text(&s["status"])))
            .filter(|s| {
                !matches!(
                    s.to_ascii_lowercase().as_str(),
                    "done"
                        | "finished"
                        | "completed"
                        | "failed"
                        | "error"
                        | "cancelled"
                        | "canceled"
                        | "terminated"
                        | "stopped"
                        | "success"
                        | "succeeded"
                )
            })
            .count() as u32;
        let kind = Kind::StatusSnapshot {
            raw_state,
            waiting_for_approval,
            pending_input_count: number(&v["pending_input_count"])
                .unwrap_or_default()
                .min(u32::MAX as u64) as u32,
            reported_subagent_count,
            context_used_pct: None,
        };
        Ok(vec![signal(&v, id, ctx, SignalSource::Statusline, kind)])
    }
    fn build_install_plan(
        &self,
        paths: &dyn PathsProvider,
        builder: &dyn HookCommandBuilder,
        bin: &Path,
        opts: &InstallOptions,
    ) -> io::Result<InstallPlan> {
        install::plan(paths, builder, bin, opts)
    }
}
