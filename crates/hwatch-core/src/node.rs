use super::*;
use AgentState::*;
use NormalizedSignalKind as Signal;
use std::collections::BTreeSet;

pub(super) struct Node {
    pub view: AgentNode,
    pub start_id: Option<u64>,
    pub seen_at: u64,
    // Active children only. A sleeping child keeps its root_id in the node map.
    pub confirmed_children: BTreeSet<String>,
    pub turn_epoch: u64,
    pub telemetry: Telemetry,
    last_observation: Option<(u64, SignalSource)>,
    last_hook_at: Option<u64>,
    last_execution_num: Option<u64>,
    // The root can be finished while its children keep the node delegating.
    root_turn_ended: bool,
    root_confirmed_done: bool,
    attention: Option<AttentionReason>,
    state: AgentState,
    tool: Option<ActiveTool>,
    shown_since: u64,
    done_since: Option<u64>,
}

pub fn is_confirmed_done(
    reason: TurnEndReason,
    has_error: bool,
    fully_idle: bool,
    continuation_active: bool,
) -> bool {
    reason == TurnEndReason::NoToolCall && fully_idle && !continuation_active && !has_error
}

fn busy(state: AgentState) -> bool {
    matches!(state, Thinking | ToolUse | Delegating)
}

impl Node {
    pub fn new(s: &NormalizedSignal, id: String, now: u64) -> Self {
        Self {
            view: AgentNode {
                id,
                root_id: None,
                parent_id: None,
                provider: s.provider.clone(),
                host: s.host.clone(),
                pid_namespace: None,
                pid: None,
                cwd_name: None,
                model: None,
                state: Idle,
                stale: false,
                active_tool: None,
                active_subagents: 0,
                updated_at: timestamp(now),
            },
            start_id: None,
            seen_at: now,
            confirmed_children: BTreeSet::new(),
            turn_epoch: 0,
            telemetry: Telemetry::default(),
            last_observation: None,
            last_hook_at: None,
            last_execution_num: None,
            root_turn_ended: false,
            root_confirmed_done: false,
            attention: None,
            state: Idle,
            tool: None,
            shown_since: now,
            done_since: None,
        }
    }

    pub fn accepts_time(&self, s: &NormalizedSignal) -> bool {
        if let Some((at, source)) = self.last_observation
            && (s.observed_at_ms < at
                || (s.observed_at_ms == at
                    && source == SignalSource::Hook
                    && s.source == SignalSource::Statusline))
        {
            return false;
        }
        true
    }

    fn hook_protected(&self, s: &NormalizedSignal, config: &EngineConfig) -> bool {
        self.last_hook_at
            .is_some_and(|at| s.observed_at_ms.saturating_sub(at) < config.hook_priority_window_ms)
    }

    // Evaluate before recording this observation so admission and reduction agree.
    fn starts_turn(&self, s: &NormalizedSignal, config: &EngineConfig) -> bool {
        if matches!(s.kind, Signal::TurnStarted) {
            // A tool error may be followed by another invocation in the same turn.
            return self.turn_epoch == 0
                || self.root_turn_ended
                || matches!(self.state, Idle | Done);
        }
        // A continuation is also evidence of an active turn when its start was missed.
        if self.turn_epoch == 0
            && matches!(
                s.kind,
                Signal::TurnFinished {
                    continuation_active: true,
                    ..
                }
            )
        {
            return true;
        }
        if !self.root_turn_ended {
            return false;
        }
        match s.kind {
            Signal::ToolStarted { .. }
            | Signal::ToolFinished { .. }
            | Signal::AttentionRequired { .. }
            | Signal::StatusSnapshot {
                waiting_for_approval: true,
                ..
            } => true,
            Signal::StatusSnapshot {
                raw_state: Some(Thinking | ToolUse),
                ..
            } => {
                // Positive activity may interrupt done/idle immediately. A protected
                // delegating or error state requires an observation outside the window.
                matches!(self.state, Done | Idle) || !self.hook_protected(s, config)
            }
            _ => false,
        }
    }

    pub fn accepts(&self, s: &NormalizedSignal, config: &EngineConfig) -> bool {
        self.accepts_time(s)
            && (self.turn_epoch == 0
                || self.starts_turn(s, config)
                || !matches!((s.execution_num, self.last_execution_num), (Some(n), Some(last)) if n < last))
    }

    fn set(&mut self, state: AgentState, now: u64) {
        if state != NeedsAttention {
            self.attention = None;
        }
        if state != ToolUse {
            self.tool = None;
        }
        if self.state != state {
            self.done_since = (state == Done).then_some(now);
            self.state = state;
        }
    }

    fn request_attention(&mut self, reason: AttentionReason, now: u64) -> Option<AttentionReason> {
        self.root_confirmed_done = false;
        self.set(NeedsAttention, now);
        (self.attention.replace(reason) != Some(reason)).then_some(reason)
    }

    pub fn touch(&mut self, now: u64) {
        self.seen_at = now;
        self.view.updated_at = timestamp(now);
        self.view.stale = false;
    }

    pub fn recount(&mut self, now: u64) {
        self.view.active_subagents = self
            .telemetry
            .reported_subagent_count
            .max(self.confirmed_children.len() as u32);
        match self.state {
            Idle | Done if self.view.active_subagents > 0 => self.set(Delegating, now),
            Delegating if self.view.active_subagents == 0 => {
                self.set(if self.root_confirmed_done { Done } else { Idle }, now);
            }
            _ => {}
        }
    }

    pub fn turn_ended(&self) -> bool {
        self.root_turn_ended
    }

    pub fn deactivate_child(&mut self, id: &str) -> bool {
        if !self.confirmed_children.remove(id) {
            return false;
        }
        // Retire this child's share of an older count until the next snapshot.
        // Keep any anonymous workers reported alongside the known children.
        self.telemetry.reported_subagent_count =
            self.telemetry.reported_subagent_count.saturating_sub(1);
        true
    }

    pub fn child_lost(&mut self, now: u64) {
        // Loss of observation is not a successful completion signal.
        self.root_confirmed_done = false;
        self.recount(now);
    }

    pub fn reduce(
        &mut self,
        s: &NormalizedSignal,
        now: u64,
        config: &EngineConfig,
    ) -> Option<AttentionReason> {
        self.touch(now);
        self.last_observation = Some((s.observed_at_ms, s.source));
        if let Some(pid) = s.pid {
            if self.view.pid != Some(pid) || self.view.pid_namespace != s.pid_namespace {
                self.start_id = None;
            }
            self.view.pid = Some(pid);
            self.view.pid_namespace.clone_from(&s.pid_namespace);
            self.start_id = s.process_start_id.or(self.start_id);
        } else if self.view.pid.is_none() && s.pid_namespace.is_some() {
            self.view.pid_namespace.clone_from(&s.pid_namespace);
        }
        if let Some(model) = &s.model
            && (s.source == SignalSource::Hook
                || (s.source == SignalSource::Statusline
                    && self.view.model.is_none()
                    && !self.hook_protected(s, config)))
            && self.view.model.as_ref() != Some(model)
        {
            self.view.model = Some(model.clone());
        }
        if s.cwd_name.is_some() {
            self.view.cwd_name.clone_from(&s.cwd_name);
        }
        if self.starts_turn(s, config) {
            self.turn_epoch += 1;
            self.last_execution_num = None;
            self.root_turn_ended = false;
            self.root_confirmed_done = false;
        }
        if self.turn_epoch > 0 && s.execution_num.is_some() {
            self.last_execution_num = s.execution_num;
        }
        if s.source == SignalSource::Hook {
            self.last_hook_at = Some(s.observed_at_ms);
        }

        match &s.kind {
            Signal::SessionStarted => {}
            Signal::TurnStarted => {
                self.set(Thinking, now);
            }
            Signal::ToolStarted {
                tool_name,
                tool_category,
            } => {
                self.root_confirmed_done = false;
                self.tool = Some(ActiveTool {
                    name: tool_name.clone(),
                    category: *tool_category,
                });
                self.set(ToolUse, now);
            }
            Signal::ToolFinished { ok, .. } => {
                self.root_confirmed_done = false;
                self.set(
                    if !ok {
                        Error
                    } else if self.view.active_subagents > 0 {
                        Delegating
                    } else {
                        Thinking
                    },
                    now,
                );
            }
            Signal::TurnFinished {
                reason,
                has_error,
                fully_idle,
                continuation_active,
            } => {
                self.root_turn_ended = *has_error
                    || matches!(
                        reason,
                        TurnEndReason::Error
                            | TurnEndReason::UserCanceled
                            | TurnEndReason::BudgetExhausted
                            | TurnEndReason::StepLimit
                    )
                    || (*fully_idle && !continuation_active);
                self.root_confirmed_done =
                    is_confirmed_done(*reason, *has_error, *fully_idle, *continuation_active);
                let state = if *has_error || *reason == TurnEndReason::Error {
                    Error
                } else if *reason == TurnEndReason::UserCanceled {
                    Idle
                } else if self.view.active_subagents > 0 {
                    Delegating
                } else if self.root_confirmed_done {
                    Done
                } else if *continuation_active || !fully_idle {
                    Thinking
                } else {
                    Idle
                };
                self.set(state, now);
            }
            Signal::AttentionRequired { reason } => {
                return self.request_attention(*reason, now);
            }
            Signal::StatusSnapshot {
                raw_state,
                waiting_for_approval,
                pending_input_count,
                reported_subagent_count,
                context_used_pct,
            } => {
                let protected = self.hook_protected(s, config);
                self.expire_done(now, config);
                self.telemetry.pending_input_count = *pending_input_count;
                self.telemetry.context_used_pct = *context_used_pct;
                if *waiting_for_approval {
                    let reason = self.request_attention(AttentionReason::Approval, now);
                    self.telemetry.reported_subagent_count = *reported_subagent_count;
                    self.recount(now);
                    return reason;
                }
                if self.state == Done && !matches!(raw_state, Some(Thinking | ToolUse)) {
                    return None;
                }
                match *raw_state {
                    Some(state @ (Thinking | ToolUse))
                        if !protected
                            || self.state == Done
                            || self.attention == Some(AttentionReason::Approval)
                            || self.state == Idle
                            || (state == ToolUse && self.state == Thinking) =>
                    {
                        self.root_confirmed_done = false;
                        self.set(state, now);
                    }
                    Some(Idle)
                        if (!protected || self.attention == Some(AttentionReason::Approval))
                            && !matches!(self.state, Done | Delegating) =>
                    {
                        self.set(Idle, now);
                    }
                    Some(Error) if !protected => {
                        self.root_confirmed_done = false;
                        self.set(Error, now);
                    }
                    None if self.attention == Some(AttentionReason::Approval) => {
                        self.set(Thinking, now)
                    }
                    _ => {}
                }
                // Positive activity and approval clearance can advance the state above.
                // Within the Hook window, snapshot counts cannot change the delegation balance.
                if protected {
                    return None;
                }
                self.telemetry.reported_subagent_count = *reported_subagent_count;
                self.recount(now);
            }
            _ => {}
        }
        None
    }

    // Keep the last published state and tool together while a transition is pending.
    pub fn pending(&self) -> bool {
        self.state != self.view.state
    }

    fn expire_done(&mut self, now: u64, config: &EngineConfig) {
        if self
            .done_since
            .is_some_and(|at| now.saturating_sub(at) >= config.done_hold_ms)
        {
            self.root_confirmed_done = false;
            self.set(Idle, now);
        }
    }

    pub fn publish(&mut self, now: u64, config: &EngineConfig) {
        self.expire_done(now, config);
        if self.view.state != self.state {
            if busy(self.view.state)
                && busy(self.state)
                && now.saturating_sub(self.shown_since) < config.min_hold_ms
            {
                return;
            }
            self.view.state = self.state;
            self.view.updated_at = timestamp(self.seen_at);
            self.shown_since = now;
        }
        self.view.active_tool.clone_from(&self.tool);
    }
}
