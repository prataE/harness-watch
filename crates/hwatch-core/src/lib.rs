//! Deterministic reducer. All times are caller-provided Unix milliseconds.
mod node;
use NormalizedSignalKind as Signal;
use WatchEventKind as Delta;
use hwatch_platform::{ProcessInspector, ProcessLiveness};
use hwatch_protocol::*;
use node::Node;
pub use node::is_confirmed_done;
use std::collections::BTreeMap;

const MAX_CLOSED_CHILDREN: usize = 4096;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub min_hold_ms: u64,
    pub hook_priority_window_ms: u64,
    pub done_hold_ms: u64,
    pub stale_after_ms: u64,
    pub attention_stale_after_ms: u64,
    pub remove_after_ms: u64,
    /// Highest priority first.
    pub priority: Vec<AgentState>,
}
impl Default for EngineConfig {
    fn default() -> Self {
        use AgentState::*;
        Self {
            min_hold_ms: 1200,
            hook_priority_window_ms: 2000,
            done_hold_ms: 5000,
            stale_after_ms: 120_000,
            attention_stale_after_ms: 300_000,
            remove_after_ms: 1_800_000,
            priority: vec![
                NeedsAttention,
                Error,
                ToolUse,
                Delegating,
                Thinking,
                Done,
                Idle,
            ],
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Telemetry {
    pub pending_input_count: u32,
    pub reported_subagent_count: u32,
    pub context_used_pct: Option<f32>,
}

#[derive(Default)]
pub struct Engine {
    config: EngineConfig,
    nodes: BTreeMap<String, Node>,
    /// Explicitly closed child sessions. This prevents late Hook observations
    /// from recreating a session after the parent has killed it.
    closed_children: BTreeMap<String, u64>,
    seq: u64,
}

fn key(s: &NormalizedSignal, session: &str) -> String {
    // Escape delimiters so distinct (provider, host, session) tuples cannot collide.
    fn escape(v: &str) -> String {
        v.replace('%', "%25").replace(':', "%3A")
    }
    format!(
        "{}:{}:{}",
        escape(&s.provider),
        escape(&s.host),
        escape(session)
    )
}

impl Engine {
    pub fn new(config: EngineConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
    pub fn node(&self, id: &str) -> Option<&AgentNode> {
        self.nodes.get(id).map(|n| &n.view)
    }
    pub fn telemetry(&self, id: &str) -> Option<&Telemetry> {
        self.nodes.get(id).map(|n| &n.telemetry)
    }

    pub fn snapshot(&self, now_ms: u64) -> WatchEvent {
        Self::event(
            self.primary(),
            self.seq,
            Delta::Snapshot {
                nodes: self.nodes.values().map(|n| n.view.clone()).collect(),
            },
            now_ms,
        )
    }

    fn primary(&self) -> Option<&AgentNode> {
        self.nodes
            .values()
            .min_by_key(|node| {
                let n = &node.view;
                (
                    n.stale,
                    self.config
                        .priority
                        .iter()
                        .position(|p| *p == n.state)
                        .unwrap_or(usize::MAX),
                    std::cmp::Reverse(&n.updated_at),
                )
            })
            .map(|n| &n.view)
    }

    fn event(primary: Option<&AgentNode>, seq: u64, kind: Delta, now: u64) -> WatchEvent {
        WatchEvent {
            schema_version: SCHEMA_VERSION,
            seq,
            timestamp: timestamp(now),
            global_state: primary.map_or(AgentState::Idle, |n| n.state),
            global_stale: primary.is_some_and(|n| n.stale),
            primary_node_id: primary.map(|n| n.id.clone()),
            kind,
        }
    }

    fn emit(&mut self, changes: Vec<Delta>, now: u64) -> Vec<WatchEvent> {
        if changes.is_empty() {
            return Vec::new();
        }
        // One reduction is atomic. Every delta shares the same final arbitration result.
        let first = self.seq + 1;
        self.seq += changes.len() as u64;
        let primary = self.primary();
        changes
            .into_iter()
            .enumerate()
            .map(|(i, kind)| Self::event(primary, first + i as u64, kind, now))
            .collect()
    }

    pub fn apply(&mut self, s: NormalizedSignal, now_ms: u64) -> Vec<WatchEvent> {
        if s.schema_version != SCHEMA_VERSION || s.session_id.trim().is_empty() {
            return vec![];
        }
        self.purge_closed_children(now_ms);
        let id = key(&s, &s.session_id);
        if self.closed_children.contains_key(&id) {
            return vec![];
        }
        let existing = self.nodes.get(&id);
        // A newer statusline can arrive between ToolFinished and its close.
        // Keep the topology change without replaying stale parent metadata.
        let accept_observation = existing.is_none_or(|n| n.accepts(&s, &self.config));
        if !accept_observation
            && !matches!(
                s.kind,
                Signal::SubagentFinished { .. } | Signal::SubagentsCleared
            )
        {
            return vec![];
        }
        let mut changes = vec![];
        let explicit = match &s.kind {
            Signal::SubagentSpawned { child_id, .. }
            | Signal::SubagentFinished { child_id, .. } => {
                if child_id.trim().is_empty() || s.source != SignalSource::Hook {
                    return vec![];
                }
                let child = key(&s, child_id);
                if self.closed_children.contains_key(&child) {
                    return vec![];
                }
                let candidate = self.nodes.get(&child);
                if child == id {
                    return vec![];
                }
                if let Some(candidate) = candidate {
                    if candidate
                        .view
                        .root_id
                        .as_ref()
                        .is_some_and(|root| root != &id)
                    {
                        return vec![];
                    }
                    // Explicit parent close is authoritative even when the
                    // child's last Hook observation arrived later.
                    if matches!(s.kind, Signal::SubagentSpawned { .. })
                        && !candidate.accepts_time(&s)
                    {
                        return vec![];
                    }
                }
                let registered = candidate.is_some_and(|c| c.view.root_id.as_ref() == Some(&id))
                    || existing.is_some_and(|r| r.confirmed_children.contains(&child));
                // A delayed invocation result must not wake a child that already stopped.
                if registered == matches!(s.kind, Signal::SubagentSpawned { .. }) {
                    return vec![];
                }
                Some(child)
            }
            Signal::SubagentsCleared if s.source != SignalSource::Hook => return vec![],
            _ => None,
        };
        let prev = existing.map(|n| n.view.clone());
        let node = self
            .nodes
            .entry(id.clone())
            .or_insert_with(|| Node::new(&s, id.clone(), now_ms));
        if accept_observation && s.source == SignalSource::Hook {
            if node.view.root_id.is_none() {
                node.view.root_id = s
                    .root_session_id
                    .as_deref()
                    .filter(|r| !r.is_empty() && *r != s.session_id)
                    .map(|r| key(&s, r));
            }
            if let Some(p) = s
                .parent_session_id
                .as_deref()
                .filter(|p| !p.is_empty() && *p != s.session_id)
            {
                node.view.parent_id = Some(key(&s, p));
            }
        }
        let attention = if accept_observation {
            node.reduce(&s, now_ms, &self.config)
        } else {
            None
        };
        let root = node.view.root_id.clone();
        let stopped = node.turn_ended();
        match (&s.kind, explicit) {
            (Signal::SubagentSpawned { .. }, Some(child)) => {
                let c = self
                    .nodes
                    .entry(child.clone())
                    .or_insert_with(|| Node::new(&s, child.clone(), now_ms));
                c.view.root_id = Some(id.clone());
                self.activate_child(&s, &id, &child, now_ms, true, &mut changes);
            }
            (Signal::SubagentFinished { ok, .. }, Some(child)) => {
                self.close_child(&id, child, *ok, now_ms, &mut changes);
                self.nodes.get_mut(&id).unwrap().recount(now_ms);
            }
            (Signal::SubagentsCleared, _) => {
                let children: Vec<_> = self
                    .nodes
                    .values()
                    .filter(|n| n.view.root_id.as_ref() == Some(&id))
                    .map(|n| n.view.id.clone())
                    .collect();
                for child in children {
                    self.close_child(&id, child, true, now_ms, &mut changes);
                }
                let r = self.nodes.get_mut(&id).unwrap();
                r.telemetry.reported_subagent_count = 0;
                r.recount(now_ms);
            }
            _ => {}
        }
        self.publish(&id, prev.as_ref(), now_ms, &mut changes);
        if let Some(reason) = attention {
            changes.push(Delta::AttentionRequired {
                node_id: id.clone(),
                reason,
            });
        }
        if let Some(root) = root
            && accept_observation
            && s.source == SignalSource::Hook
        {
            let before = self.node(&root).cloned();
            let registered = prev.as_ref().and_then(|n| n.root_id.as_ref()) == Some(&root);
            if stopped {
                if let Some(r) = self.nodes.get_mut(&root)
                    && r.deactivate_child(&id)
                {
                    r.touch(now_ms);
                    r.recount(now_ms);
                }
            } else {
                self.activate_child(&s, &root, &id, now_ms, !registered, &mut changes);
            }
            if self.nodes.contains_key(&root) {
                self.publish(&root, before.as_ref(), now_ms, &mut changes);
            }
        }
        self.emit(changes, now_ms)
    }

    fn activate_child(
        &mut self,
        s: &NormalizedSignal,
        root: &str,
        child: &str,
        now: u64,
        first_seen: bool,
        changes: &mut Vec<Delta>,
    ) {
        let r = self
            .nodes
            .entry(root.into())
            .or_insert_with(|| Node::new(s, root.into(), now));
        if !r.confirmed_children.insert(child.into()) {
            return;
        }
        r.touch(now);
        r.recount(now);
        if first_seen {
            let c = &self.nodes[child].view;
            changes.push(Delta::SubagentSpawned {
                root_id: root.into(),
                parent_id: c.parent_id.clone(),
                child: c.clone(),
            });
        }
    }

    fn close_child(
        &mut self,
        root: &str,
        child: String,
        ok: bool,
        now: u64,
        changes: &mut Vec<Delta>,
    ) {
        self.nodes.get_mut(root).unwrap().deactivate_child(&child);
        let node = self.nodes.remove(&child);
        self.remember_closed_child(child.clone(), now);
        changes.push(Delta::SubagentFinished {
            root_id: root.into(),
            ok: ok
                && !node
                    .as_ref()
                    .is_some_and(|c| c.view.state == AgentState::Error),
            parent_id: node.and_then(|c| c.view.parent_id),
            child_id: child.clone(),
        });
        changes.push(Delta::NodeRemoved {
            node_id: child,
            reason: RemovalReason::SessionEnded,
        });
    }

    fn remember_closed_child(&mut self, child: String, now: u64) {
        self.closed_children
            .insert(child, now.saturating_add(self.config.remove_after_ms));
        if self.closed_children.len() > MAX_CLOSED_CHILDREN {
            let oldest = self
                .closed_children
                .iter()
                .min_by_key(|(_, expires_at)| *expires_at)
                .map(|(id, _)| id.clone())
                .unwrap();
            self.closed_children.remove(&oldest);
        }
    }

    fn purge_closed_children(&mut self, now: u64) {
        self.closed_children
            .retain(|_, expires_at| *expires_at > now);
    }

    fn publish(
        &mut self,
        id: &str,
        previous: Option<&AgentNode>,
        now: u64,
        changes: &mut Vec<Delta>,
    ) {
        let node = self.nodes.get_mut(id).unwrap();
        node.publish(now, &self.config);
        if node.pending()
            && let Some(old) = previous
        {
            node.view.updated_at.clone_from(&old.updated_at);
        }
        if previous != Some(&node.view) {
            changes.push(Delta::NodeUpdated {
                node: node.view.clone(),
                prev_state: previous.map_or(AgentState::Idle, |p| p.state),
            });
        }
    }

    /// Advance presentation timers independently of slower OS process checks.
    pub fn tick(&mut self, now_ms: u64) -> Vec<WatchEvent> {
        let mut changes = vec![];
        for n in self.nodes.values_mut() {
            let prev_state = n.view.state;
            n.publish(now_ms, &self.config);
            if prev_state != n.view.state {
                changes.push(Delta::NodeUpdated {
                    node: n.view.clone(),
                    prev_state,
                });
            }
        }
        self.emit(changes, now_ms)
    }

    pub fn reconcile(&mut self, now_ms: u64, inspector: &dyn ProcessInspector) -> Vec<WatchEvent> {
        self.purge_closed_children(now_ms);
        let local = inspector.pid_namespace_id();
        let mut changes = vec![];
        let mut removed = BTreeMap::new();
        for (id, n) in &mut self.nodes {
            let live = match n.view.pid {
                Some(pid)
                    if !local.is_empty() && n.view.pid_namespace.as_deref() == Some(&local) =>
                {
                    inspector.check_liveness(pid, n.start_id)
                }
                _ => ProcessLiveness::Unknown,
            };
            let age = now_ms.saturating_sub(n.seen_at);
            let prev_state = n.view.state;
            let was_stale = n.view.stale;
            n.publish(now_ms, &self.config);
            let ttl = if matches!(n.view.state, AgentState::NeedsAttention | AgentState::Error) {
                self.config.attention_stale_after_ms
            } else {
                self.config.stale_after_ms
            };
            n.view.stale |= age >= ttl;
            if live == ProcessLiveness::Exited {
                removed.insert(id.clone(), RemovalReason::ProcessExited);
            } else if age >= self.config.remove_after_ms
                && (n.view.state == AgentState::Idle
                    || (n.view.stale && live != ProcessLiveness::Alive))
            {
                removed.insert(id.clone(), RemovalReason::StaleTimeout);
            } else if prev_state != n.view.state || was_stale != n.view.stale {
                changes.push(Delta::NodeUpdated {
                    node: n.view.clone(),
                    prev_state,
                });
            }
        }
        for (id, n) in &self.nodes {
            if let Some(root) = &n.view.root_id
                && removed.get(root) == Some(&RemovalReason::ProcessExited)
            {
                removed.insert(id.clone(), RemovalReason::ProcessExited);
            }
        }
        changes.retain(
            |d| !matches!(d, Delta::NodeUpdated {node,..} if removed.contains_key(&node.id)),
        );
        for (id, reason) in &removed {
            let n = self.nodes.remove(id).unwrap();
            changes.push(Delta::NodeRemoved {
                node_id: id.clone(),
                reason: *reason,
            });
            if let Some(root) = n.view.root_id
                && !removed.contains_key(&root)
                && let Some(r) = self.nodes.get_mut(&root)
                && r.confirmed_children.remove(id)
            {
                let before = r.view.clone();
                r.child_lost(now_ms);
                self.publish(&root, Some(&before), now_ms, &mut changes);
            }
        }
        self.emit(changes, now_ms)
    }
}

/// Proleptic Gregorian UTC, split into 400-year eras starting on March 1.
/// Clamp out-of-range inputs to the last four-digit RFC 3339 year.
pub fn timestamp(ms: u64) -> String {
    let ms = ms.min(253_402_300_799_999);
    let days = ms / 86_400_000 + 719468;
    let era = days / 146097;
    let d = days % 146097;
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let doy = d - (365 * y + y / 4 - y / 100);
    let m = (5 * doy + 2) / 153;
    let day = doy - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = era * 400 + y + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3600000 % 24,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}
