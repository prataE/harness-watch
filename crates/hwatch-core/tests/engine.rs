use AgentState::*;
use NormalizedSignalKind::*;
use hwatch_core::*;
use hwatch_platform::{ProcessInfo, ProcessLiveness, mock::MockPlatform};
use hwatch_protocol::*;

const ROOT: &str = "test:host:r";
fn signal(id: &str, t: u64, kind: NormalizedSignalKind) -> NormalizedSignal {
    NormalizedSignal {
        schema_version: 1,
        provider: "test".into(),
        host: "host".into(),
        source: if matches!(kind, StatusSnapshot { .. }) {
            SignalSource::Statusline
        } else {
            SignalSource::Hook
        },
        session_id: id.into(),
        pid_namespace: Some("mock:local".into()),
        pid: Some(10),
        process_start_id: None,
        root_session_id: None,
        parent_session_id: None,
        cwd_name: None,
        model: None,
        execution_num: None,
        observed_at_ms: t,
        kind,
    }
}
fn status(state: Option<AgentState>, waiting: bool, count: u32) -> NormalizedSignalKind {
    StatusSnapshot {
        raw_state: state,
        waiting_for_approval: waiting,
        pending_input_count: 3,
        reported_subagent_count: count,
        context_used_pct: Some(22.5),
    }
}
fn stop() -> NormalizedSignalKind {
    TurnFinished {
        reason: TurnEndReason::NoToolCall,
        has_error: false,
        fully_idle: true,
        continuation_active: false,
    }
}
fn tool() -> NormalizedSignalKind {
    ToolStarted {
        tool_name: "test".into(),
        tool_category: ToolCategory::Read,
    }
}
fn root(e: &mut Engine, t: u64, kind: NormalizedSignalKind) -> AgentState {
    e.apply(signal("r", t, kind), t);
    e.node(ROOT).unwrap().state
}
fn immediate() -> Engine {
    Engine::new(EngineConfig {
        min_hold_ms: 0,
        ..Default::default()
    })
}

#[test]
fn approval_clears_without_dismissing_unrelated_input() {
    let mut e = Engine::default();
    root(&mut e, 0, TurnStarted);
    assert_eq!(root(&mut e, 1, status(None, true, 0)), NeedsAttention);
    assert_eq!(root(&mut e, 2, status(None, false, 0)), Thinking);
    root(
        &mut e,
        3,
        AttentionRequired {
            reason: AttentionReason::UserInput,
        },
    );
    assert_eq!(root(&mut e, 3000, status(None, false, 0)), NeedsAttention);
    let updated = e.apply(signal("r", 3001, status(None, true, 0)), 3001);
    assert!(matches!(
        updated.last().unwrap().kind,
        WatchEventKind::AttentionRequired {
            reason: AttentionReason::Approval,
            ..
        }
    ));
}

#[test]
fn child_retry_numbers_never_suppress_a_parent_finish() {
    let mut e = immediate();
    let mut child = signal("c", 1, TurnStarted);
    child.root_session_id = Some("r".into());
    child.parent_session_id = Some("middle".into());
    e.apply(child.clone(), 1);
    child.kind = tool();
    child.execution_num = Some(9);
    child.observed_at_ms = 2;
    e.apply(child, 2);
    let mut end = signal(
        "r",
        3,
        SubagentFinished {
            child_id: "c".into(),
            ok: true,
        },
    );
    end.execution_num = Some(0);
    let events = e.apply(end, 3);
    assert!(events.iter().any(|v|matches!(&v.kind, WatchEventKind::SubagentFinished{parent_id:Some(p),..} if p=="test:host:middle")));
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
}

#[test]
fn new_activity_after_terminal_stop_resets_retry_gate_even_without_turn_start() {
    for activity in [
        tool(),
        ToolFinished {
            tool_name: "test".into(),
            tool_category: ToolCategory::Read,
            ok: true,
        },
        status(Some(Thinking), false, 0),
        status(Some(ToolUse), false, 0),
    ] {
        let mut e = immediate();
        root(&mut e, 0, TurnStarted);
        let mut end = signal("r", 1, stop());
        end.execution_num = Some(8);
        e.apply(end.clone(), 1);
        let mut next = signal("r", 2, activity);
        next.execution_num = Some(0);
        e.apply(next, 2);
        assert!(matches!(e.node(ROOT).unwrap().state, Thinking | ToolUse));
        end.observed_at_ms = 3;
        end.execution_num = Some(0);
        assert_eq!(e.apply(end, 3)[0].global_state, Done);
    }
    // A tool without its own retry number must also invalidate the previous turn.
    let mut e = immediate();
    root(&mut e, 0, TurnStarted);
    let mut end = signal("r", 1, stop());
    end.execution_num = Some(8);
    e.apply(end.clone(), 1);
    assert_eq!(root(&mut e, 2, tool()), ToolUse);
    end.observed_at_ms = 3;
    end.execution_num = Some(0);
    assert_eq!(e.apply(end, 3)[0].global_state, Done);
}

#[test]
fn inferred_turn_keeps_first_tool_execution_number() {
    let mut e = immediate();
    root(&mut e, 0, TurnStarted);
    let mut end = signal("r", 1, stop());
    end.execution_num = Some(8);
    e.apply(end.clone(), 1);
    let mut next = signal("r", 2, tool());
    next.execution_num = Some(2);
    e.apply(next, 2);
    assert_eq!(e.node(ROOT).unwrap().state, ToolUse);
    end.observed_at_ms = 3;
    end.execution_num = Some(1);
    assert!(e.apply(end.clone(), 3).is_empty());
    assert_eq!(e.node(ROOT).unwrap().state, ToolUse);
    end.observed_at_ms = 4;
    end.execution_num = Some(2);
    assert_eq!(e.apply(end, 4)[0].global_state, Done);
}

#[test]
fn incomplete_stop_keeps_same_turn_retry_gate() {
    for (fully_idle, continuation_active) in [(false, false), (true, true), (false, true)] {
        let mut e = immediate();
        root(&mut e, 0, TurnStarted);
        let mut end = signal(
            "r",
            1,
            TurnFinished {
                reason: TurnEndReason::NoToolCall,
                has_error: false,
                fully_idle,
                continuation_active,
            },
        );
        end.execution_num = Some(2);
        e.apply(end, 1);
        let mut late = signal("r", 2, tool());
        late.execution_num = Some(1);
        assert!(e.apply(late, 2).is_empty());
        assert_eq!(e.node(ROOT).unwrap().state, Thinking);
    }
}

#[test]
fn delegating_root_restarts_from_fresh_activity_snapshot() {
    for state in [Thinking, ToolUse] {
        let mut e = immediate();
        root(&mut e, 0, TurnStarted);
        root(
            &mut e,
            1,
            SubagentSpawned {
                child_id: "c".into(),
                role_hint: None,
            },
        );
        let mut end = signal("r", 2, stop());
        end.execution_num = Some(8);
        e.apply(end.clone(), 2);
        assert_eq!(e.node(ROOT).unwrap().state, Delegating);
        assert_eq!(
            root(&mut e, 2001, status(Some(state), false, 0)),
            Delegating
        );
        assert_eq!(root(&mut e, 2002, status(Some(state), false, 0)), state);
        end.observed_at_ms = 2003;
        end.execution_num = Some(0);
        assert!(!e.apply(end, 2003).is_empty());
        assert_eq!(e.node(ROOT).unwrap().state, Delegating);
        assert_eq!(
            root(
                &mut e,
                2004,
                SubagentFinished {
                    child_id: "c".into(),
                    ok: true
                }
            ),
            Done
        );
    }
}

#[test]
fn delegating_root_starts_fresh_after_stop_even_when_turn_start_is_missing() {
    for activity in [
        tool(),
        ToolFinished {
            tool_name: "test".into(),
            tool_category: ToolCategory::Read,
            ok: true,
        },
    ] {
        let mut e = immediate();
        root(&mut e, 0, TurnStarted);
        root(
            &mut e,
            1,
            SubagentSpawned {
                child_id: "c".into(),
                role_hint: None,
            },
        );
        let mut end = signal("r", 2, stop());
        end.execution_num = Some(8);
        e.apply(end.clone(), 2);
        assert_eq!(e.node(ROOT).unwrap().state, Delegating);

        let mut next = signal("r", 3, activity);
        if matches!(next.kind, ToolFinished { .. }) {
            next.execution_num = Some(0);
        }
        assert!(!e.apply(next, 3).is_empty());
        end.execution_num = Some(0);
        end.observed_at_ms = 4;
        assert!(!e.apply(end, 4).is_empty());
        assert_eq!(e.node(ROOT).unwrap().state, Delegating);
        assert_eq!(
            root(
                &mut e,
                5,
                SubagentFinished {
                    child_id: "c".into(),
                    ok: true
                }
            ),
            Done
        );
    }
}

#[test]
fn protected_snapshot_cannot_finish_a_delegating_root() {
    let mut e = immediate();
    assert_eq!(root(&mut e, 0, status(Some(Idle), false, 1)), Delegating);
    assert_eq!(root(&mut e, 1, stop()), Delegating);
    for t in [2, 2000] {
        assert_eq!(root(&mut e, t, status(Some(Idle), false, 0)), Delegating);
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 1);
        assert_eq!(e.telemetry(ROOT).unwrap().reported_subagent_count, 1);
    }
    assert_eq!(root(&mut e, 2001, status(Some(Idle), false, 0)), Done);
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
}

#[test]
fn lost_child_cannot_confirm_completion() {
    for (live, reason) in [
        (ProcessLiveness::Exited, RemovalReason::ProcessExited),
        (ProcessLiveness::Unknown, RemovalReason::StaleTimeout),
    ] {
        let mut pal = MockPlatform::new("test");
        pal.liveness.insert(11, live);
        pal.liveness.insert(10, ProcessLiveness::Alive);
        let mut e = immediate();
        let mut child = signal("c", 0, TurnStarted);
        child.pid = Some(11);
        child.root_session_id = Some("r".into());
        e.apply(child, 0);
        assert_eq!(root(&mut e, 1_799_999, stop()), Delegating);
        let events = e.reconcile(1_800_000, &pal);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev.kind,WatchEventKind::NodeRemoved{reason:r,..} if r==reason))
        );
        assert!(events.iter().all(|ev| ev.global_state != Done));
        assert_eq!(e.node(ROOT).unwrap().state, Idle);
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
    }
}

#[test]
fn late_idle_count_cannot_break_done_or_hook_protection() {
    let mut e = immediate();
    root(&mut e, 0, stop());
    for at in [1, 2001, 4999] {
        assert_eq!(root(&mut e, at, status(Some(Idle), false, 2)), Done);
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
    }
    assert_eq!(root(&mut e, 5001, status(Some(Idle), false, 2)), Delegating);
    let mut e = immediate();
    root(
        &mut e,
        0,
        ToolFinished {
            tool_name: "test".into(),
            tool_category: ToolCategory::Read,
            ok: false,
        },
    );
    assert_eq!(root(&mut e, 1, status(Some(Idle), false, 2)), Error);
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
    assert_eq!(root(&mut e, 2, status(Some(Idle), true, 2)), NeedsAttention);
}

#[test]
fn utc_timestamps() {
    assert_eq!(timestamp(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(timestamp(951782400123), "2000-02-29T00:00:00.123Z");
    assert_eq!(timestamp(u64::MAX), "9999-12-31T23:59:59.999Z");
}

#[test]
fn lifecycle_and_stop_matrix() {
    let mut e = immediate();
    assert_eq!(root(&mut e, 0, SessionStarted), Idle);
    assert_eq!(root(&mut e, 1, TurnStarted), Thinking);
    assert_eq!(root(&mut e, 2, tool()), ToolUse);
    assert_eq!(
        e.node(ROOT).unwrap().active_tool.as_ref().unwrap().category,
        ToolCategory::Read
    );
    for ok in [true, false] {
        assert_eq!(
            root(
                &mut e,
                3,
                ToolFinished {
                    tool_name: "test".into(),
                    tool_category: ToolCategory::Read,
                    ok
                }
            ),
            if ok { Thinking } else { Error }
        );
        assert!(e.node(ROOT).unwrap().active_tool.is_none());
    }
    use TurnEndReason as R;
    for (reason, has_error, fully_idle, continuation_active, state) in [
        (R::NoToolCall, false, true, false, Done),
        (R::Error, false, true, false, Error),
        (R::NoToolCall, true, true, false, Error),
        (R::UserCanceled, false, false, true, Idle),
        (R::NoToolCall, false, false, false, Thinking),
        (R::NoToolCall, false, true, true, Thinking),
        (R::BudgetExhausted, false, true, false, Idle),
        (R::StepLimit, false, true, false, Idle),
    ] {
        assert_eq!(
            root(
                &mut e,
                4,
                TurnFinished {
                    reason,
                    has_error,
                    fully_idle,
                    continuation_active
                }
            ),
            state
        );
    }
}

#[test]
fn tool_error_does_not_end_a_continuing_root_turn() {
    let mut e = immediate();
    let mut ongoing = signal(
        "r",
        1,
        TurnFinished {
            reason: TurnEndReason::NoToolCall,
            has_error: false,
            fully_idle: false,
            continuation_active: true,
        },
    );
    ongoing.execution_num = Some(2);
    e.apply(ongoing, 1);
    let failed_tool = ToolFinished {
        tool_name: "test".into(),
        tool_category: ToolCategory::Read,
        ok: false,
    };
    assert_eq!(root(&mut e, 2, failed_tool), Error);
    assert_eq!(root(&mut e, 3, TurnStarted), Thinking);
    let mut end = signal("r", 4, stop());
    end.execution_num = Some(1);
    assert!(e.apply(end.clone(), 4).is_empty());
    assert_eq!(e.node(ROOT).unwrap().state, Thinking);
    end.observed_at_ms = 5;
    end.execution_num = Some(2);
    assert_eq!(e.apply(end, 5)[0].global_state, Done);
}

#[test]
fn repeated_invocation_does_not_reset_continuation_retry_number() {
    for observed_start in [true, false] {
        let mut e = immediate();
        if observed_start {
            root(&mut e, 0, TurnStarted);
        }
        let mut ongoing = signal(
            "r",
            1,
            TurnFinished {
                reason: TurnEndReason::NoToolCall,
                has_error: false,
                fully_idle: false,
                continuation_active: true,
            },
        );
        ongoing.execution_num = Some(2);
        e.apply(ongoing, 1);
        assert_eq!(root(&mut e, 2, TurnStarted), Thinking);
        let mut end = signal("r", 3, stop());
        end.execution_num = Some(1);
        assert!(e.apply(end.clone(), 3).is_empty());
        assert_eq!(e.node(ROOT).unwrap().state, Thinking);
        end.observed_at_ms = 4;
        end.execution_num = Some(2);
        assert_eq!(e.apply(end, 4)[0].global_state, Done);
    }
}

#[test]
fn idle_non_success_stops_end_activity_without_reporting_completion() {
    for reason in [
        TurnEndReason::Other,
        TurnEndReason::BudgetExhausted,
        TurnEndReason::StepLimit,
    ] {
        let mut e = immediate();
        root(&mut e, 0, TurnStarted);
        let mut end = signal(
            "r",
            1,
            TurnFinished {
                reason,
                has_error: false,
                fully_idle: true,
                continuation_active: false,
            },
        );
        end.execution_num = Some(2);
        assert_eq!(e.apply(end, 1)[0].global_state, Idle);
        let mut start = signal("r", 2, TurnStarted);
        start.execution_num = Some(0);
        assert_eq!(e.apply(start, 2)[0].global_state, Thinking);
    }
}

#[test]
fn retry_gate_expires_on_turn_boundary_and_requires_confirmed_turn() {
    let mut e = immediate();
    let mut send = |at, kind, execution_num| {
        let mut s = signal("r", at, kind);
        s.execution_num = Some(execution_num);
        e.apply(s, at);
        e.node(ROOT).unwrap().state
    };
    assert_eq!(send(1, tool(), 8), ToolUse);
    assert_eq!(send(2, stop(), 0), Done);
    assert_eq!(send(3, TurnStarted, 9), Thinking);
    assert_eq!(send(4, tool(), 7), Thinking);
    assert_eq!(send(4, tool(), 9), ToolUse);
    assert_eq!(send(5, stop(), 6), ToolUse);
    assert_eq!(send(6, TurnStarted, 0), ToolUse);
    assert_eq!(send(7, stop(), 9), Done);
    assert_eq!(send(8, TurnStarted, 0), Thinking);
    assert_eq!(send(9, stop(), 0), Done);
}

#[test]
fn hook_ties_fresh_approval_and_done_hold() {
    let mut e = Engine::default();
    assert_eq!(root(&mut e, 10, TurnStarted), Thinking);
    assert_eq!(root(&mut e, 20, status(Some(Idle), false, 0)), Thinking);
    assert_eq!(root(&mut e, 21, stop()), Done);
    for t in [20, 21] {
        assert!(
            e.apply(signal("r", t, status(None, true, 0)), 22)
                .is_empty()
        );
    }
    assert_eq!(root(&mut e, 4000, status(Some(Idle), false, 0)), Done);
    assert!(e.tick(5020).is_empty());
    assert_eq!(e.tick(5021)[0].global_state, Idle);
    assert_eq!(root(&mut e, 5100, stop()), Done);
    assert_eq!(
        root(&mut e, 5110, status(Some(Thinking), false, 0)),
        Thinking
    );
    let ev = e.apply(signal("r", 5120, status(None, true, 0)), 5120);
    assert!(matches!(
        ev.last().unwrap().kind,
        WatchEventKind::AttentionRequired {
            reason: AttentionReason::Approval,
            ..
        }
    ));
    assert_eq!(ev[0].global_state, NeedsAttention);
    assert_eq!(root(&mut e, 5130, stop()), Done);
    assert_eq!(root(&mut e, 5140, status(None, true, 0)), NeedsAttention);
    assert_eq!(root(&mut e, 5150, TurnStarted), Thinking);
    assert_eq!(root(&mut e, 7150, status(Some(Idle), false, 0)), Idle);
}

#[test]
fn debounce_coalesces_without_delaying_attention_or_error() {
    let mut e = Engine::default();
    root(&mut e, 0, TurnStarted);
    assert!(e.apply(signal("r", 10, tool()), 10).is_empty());
    assert!(e.tick(1199).is_empty());
    assert_eq!(e.tick(1200)[0].global_state, ToolUse);
    assert_eq!(root(&mut e, 1210, TurnStarted), ToolUse);
    assert_eq!(root(&mut e, 1220, status(None, true, 0)), NeedsAttention);
    assert_eq!(root(&mut e, 1230, TurnStarted), Thinking);
    assert_eq!(
        root(
            &mut e,
            1240,
            ToolFinished {
                tool_name: "test".into(),
                tool_category: ToolCategory::Read,
                ok: false
            }
        ),
        Error
    );
    assert!(e.tick(3000).is_empty());
}

#[test]
fn two_tracks_do_not_double_count_or_invent_children() {
    let mut e = immediate();
    assert_eq!(root(&mut e, 1, status(None, false, 2)), Delegating);
    assert_eq!(e.node_count(), 1);
    assert_eq!(e.telemetry(ROOT).unwrap().pending_input_count, 3);
    let mut child = signal("c", 2, TurnStarted);
    child.root_session_id = Some("r".into());
    let events = e.apply(child.clone(), 2);
    assert!(events.iter().any(|v|matches!(&v.kind,WatchEventKind::SubagentSpawned{parent_id:None,child,..} if child.root_id.as_deref()==Some(ROOT))));
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 2);
    root(&mut e, 3, status(None, false, 0));
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 1);
    assert!(
        e.apply(
            signal(
                "r",
                4,
                SubagentFinished {
                    child_id: "missing".into(),
                    ok: true
                }
            ),
            4
        )
        .is_empty()
    );
    assert_eq!(root(&mut e, 5, stop()), Delegating);
    child.kind = stop();
    child.observed_at_ms = 6;
    let events = e.apply(child, 6);
    assert!(!events.iter().any(|v| matches!(
        &v.kind,
        WatchEventKind::SubagentFinished { .. } | WatchEventKind::NodeRemoved { .. }
    )));
    assert_eq!(e.node(ROOT).unwrap().state, Done);
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
}

#[test]
fn new_turn_resets_completion_and_explicit_child_removal() {
    let mut e = immediate();
    assert_eq!(
        root(
            &mut e,
            0,
            SubagentSpawned {
                child_id: "c".into(),
                role_hint: None
            }
        ),
        Delegating
    );
    assert_eq!(root(&mut e, 1, stop()), Delegating);
    assert_eq!(root(&mut e, 2, TurnStarted), Thinking);
    assert_eq!(
        root(
            &mut e,
            3,
            ToolFinished {
                tool_name: "test".into(),
                tool_category: ToolCategory::Read,
                ok: true
            }
        ),
        Delegating
    );
    assert_eq!(
        root(
            &mut e,
            4,
            SubagentFinished {
                child_id: "c".into(),
                ok: true
            }
        ),
        Idle
    );
    assert_eq!(e.node_count(), 1);
}

#[test]
fn arbitration_prefers_fresh_then_configured_priority_then_recency() {
    let pal = MockPlatform::new("test");
    let mut e = Engine::default();
    root(&mut e, 0, status(None, true, 0));
    e.apply(signal("b", 299999, tool()), 299999);
    assert_eq!(e.snapshot(299999).global_state, NeedsAttention);
    e.reconcile(300000, &pal);
    assert_eq!(e.snapshot(300000).global_state, ToolUse);
    e.reconcile(420000, &pal);
    let all = e.snapshot(420000);
    assert!(all.global_stale);
    assert_eq!(all.global_state, NeedsAttention);
    assert_eq!(root(&mut e, 421000, TurnStarted), Thinking);
    assert!(!e.snapshot(421000).global_stale);
    let mut e = Engine::new(EngineConfig {
        priority: vec![Thinking, ToolUse],
        ..Default::default()
    });
    root(&mut e, 0, TurnStarted);
    e.apply(signal("b", 1, tool()), 1);
    assert_eq!(e.snapshot(1).global_state, Thinking);
    e.apply(signal("c", 2, TurnStarted), 2);
    assert_eq!(
        e.snapshot(2).primary_node_id.as_deref(),
        Some("test:host:c")
    );
}

#[test]
fn watchdog_checks_namespace_and_never_invents_idle() {
    let mut pal = MockPlatform::new("test");
    pal.liveness.insert(10, ProcessLiveness::Exited);
    let mut e = Engine::default();
    for (id, ns) in [("a", None), ("b", Some("other")), ("c", Some(""))] {
        let mut s = signal(id, 0, tool());
        s.pid_namespace = ns.map(String::from);
        e.apply(s, 0);
    }
    assert!(e.reconcile(119999, &pal).is_empty());
    let stale = e.reconcile(120000, &pal);
    assert_eq!(stale.len(), 3);
    assert!(
        stale
            .iter()
            .all(|ev| ev.global_stale && ev.global_state == ToolUse)
    );
    let removed = e.reconcile(1800000, &pal);
    assert_eq!(removed.len(), 3);
    assert!(removed.iter().all(|ev| matches!(
        ev.kind,
        WatchEventKind::NodeRemoved {
            reason: RemovalReason::StaleTimeout,
            ..
        }
    )));
}

#[test]
fn pid_reuse_removes_entire_tree_but_alive_active_nodes_persist() {
    let mut pal = MockPlatform::new("test");
    pal.processes.insert(
        10,
        ProcessInfo {
            pid: 10,
            parent_pid: None,
            name: "test".into(),
            process_start_id: Some(1),
        },
    );
    let mut e = Engine::default();
    let mut s = signal("r", 0, TurnStarted);
    s.process_start_id = Some(1);
    e.apply(s, 0);
    e.reconcile(1800000, &pal);
    assert!(e.node(ROOT).unwrap().stale);
    root(
        &mut e,
        1800001,
        SubagentSpawned {
            child_id: "c".into(),
            role_hint: None,
        },
    );
    pal.processes.get_mut(&10).unwrap().process_start_id = Some(2);
    let ev = e.reconcile(1800002, &pal);
    assert_eq!(ev.len(), 2);
    assert!(ev.iter().all(|v| matches!(
        v.kind,
        WatchEventKind::NodeRemoved {
            reason: RemovalReason::ProcessExited,
            ..
        }
    )));
    assert_eq!(e.node_count(), 0);
}

#[test]
fn orchestrator_switches_while_thinking() {
    let mut e = immediate();
    let planner = "gemini-4-neon-high";
    for (t, model) in [(1, planner), (2, "gemini-helium-high"), (3, planner)] {
        let mut s = signal("r", t, TurnStarted);
        s.model = Some(model.into());
        assert!(e.apply(s,t).iter().any(|event| matches!(&event.kind,
            WatchEventKind::NodeUpdated {node,..} if node.state == Thinking && node.model.as_deref() == Some(model))));
    }
    for (t, kind) in [(2, TurnStarted), (4, status(Some(Idle), false, 0))] {
        let mut s = signal("r", t, kind);
        s.model = Some("stale".into());
        e.apply(s, 5);
        assert_eq!(e.node(ROOT).unwrap().model.as_deref(), Some(planner));
    }
}

#[test]
fn statusline_model_only_fills_missing_evidence() {
    let mut e = immediate();
    let mut s = signal("r", 10000, status(Some(Thinking), false, 0));
    s.model = Some("fresh".into());
    e.apply(s, 10000);
    assert_eq!(e.node(ROOT).unwrap().model.as_deref(), Some("fresh"));

    let execution = "gemini-helium-high";
    let mut hook = signal("r", 11000, TurnStarted);
    hook.model = Some(execution.into());
    e.apply(hook, 11000);
    for (t, state, expected) in [(13001, Thinking, Thinking), (16001, Idle, Done)] {
        if expected == Done {
            assert_eq!(root(&mut e, 14000, stop()), Done);
        }
        let mut snapshot = signal("r", t, status(Some(state), false, 0));
        snapshot.model = Some("Orchestrator (Neon)".into());
        e.apply(snapshot, t);
        let node = e.node(ROOT).unwrap();
        assert_eq!(node.state, expected);
        assert_eq!(node.model.as_deref(), Some(execution));
    }
}

#[test]
fn stop_sleeps_and_wake_reuses_the_child_until_explicit_close() {
    let mut e = immediate();
    root(&mut e, 0, status(None, false, 1));
    let mut child = signal("c", 1, TurnStarted);
    child.root_session_id = Some("r".into());
    e.apply(child.clone(), 1);
    assert_eq!(root(&mut e, 2, stop()), Delegating);
    child.kind = stop();
    child.observed_at_ms = 3;
    e.apply(child.clone(), 3);
    assert_eq!(e.node(ROOT).unwrap().state, Done);
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
    assert_eq!(e.node("test:host:c").unwrap().state, Done);
    root(
        &mut e,
        4,
        SubagentSpawned {
            child_id: "c".into(),
            role_hint: None,
        },
    );
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
    e.tick(5003);
    assert_eq!(e.node("test:host:c").unwrap().state, Idle);
    for (t, activity) in [(5004, TurnStarted), (5006, tool())] {
        child.kind = activity;
        child.observed_at_ms = t;
        let events = e.apply(child.clone(), t);
        assert!(
            !events
                .iter()
                .any(|v| matches!(v.kind, WatchEventKind::SubagentSpawned { .. }))
        );
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 1);
        child.kind = stop();
        child.observed_at_ms = t + 1;
        e.apply(child.clone(), t + 1);
    }
    let close = SubagentFinished {
        child_id: "c".into(),
        ok: true,
    };
    assert!(
        e.apply(signal("other", 5008, close.clone()), 5008)
            .is_empty()
    );
    let events = e.apply(signal("r", 5008, close), 5008);
    assert!(
        matches!(&events[0].kind,WatchEventKind::SubagentFinished{child_id,ok:true,..} if child_id=="test:host:c")
    );
    assert!(
        matches!(&events[1].kind,WatchEventKind::NodeRemoved{node_id, reason:RemovalReason::SessionEnded} if node_id=="test:host:c")
    );
    assert_eq!(e.node_count(), 1);
}

#[test]
fn clear_closes_active_sleeping_and_failed_children_only_under_its_root() {
    let mut e = immediate();
    for (id, root_id) in [("a", "r"), ("b", "r"), ("c", "r"), ("d", "other")] {
        let mut s = signal(id, 1, TurnStarted);
        s.root_session_id = Some(root_id.into());
        e.apply(s.clone(), 1);
        if matches!(id, "b" | "c") {
            s.kind = stop();
            if let TurnFinished { has_error, .. } = &mut s.kind {
                *has_error = id == "c";
            }
            s.observed_at_ms = 2;
            e.apply(s, 2);
        }
    }
    root(
        &mut e,
        3,
        ToolFinished {
            tool_name: "manage_subagents".into(),
            tool_category: ToolCategory::Subagent,
            ok: true,
        },
    );
    let events = e.apply(signal("r", 3, SubagentsCleared), 3);
    for (i, id) in ["test:host:a", "test:host:b", "test:host:c"]
        .iter()
        .enumerate()
    {
        assert!(
            matches!(&events[i*2].kind,WatchEventKind::SubagentFinished{child_id,ok,..} if child_id==id && *ok==(i!=2))
        );
        assert!(
            matches!(&events[i*2+1].kind,WatchEventKind::NodeRemoved{node_id,reason:RemovalReason::SessionEnded} if node_id==id)
        );
    }
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
    assert_ne!(e.node(ROOT).unwrap().state, Delegating);
    assert_eq!(e.node("test:host:other").unwrap().active_subagents, 1);
    assert_eq!(e.node_count(), 3);
}

#[test]
fn parent_close_removes_children_with_later_hook_timestamps() {
    for clear_all in [false, true] {
        let mut e = immediate();
        root(&mut e, 1, TurnStarted);
        let mut child = signal("c", 200, TurnStarted);
        child.root_session_id = Some("r".into());
        e.apply(child, 201);
        root(&mut e, 2, stop());
        assert_eq!(e.node(ROOT).unwrap().state, Delegating);
        let close = if clear_all {
            SubagentsCleared
        } else {
            SubagentFinished {
                child_id: "c".into(),
                ok: true,
            }
        };
        let events = e.apply(signal("r", 100, close), 202);
        assert!(
            matches!(&events[0].kind, WatchEventKind::SubagentFinished { child_id, .. }
            if child_id == "test:host:c")
        );
        assert!(matches!(&events[1].kind, WatchEventKind::NodeRemoved {
            node_id, reason: RemovalReason::SessionEnded
        } if node_id == "test:host:c"));
        assert!(e.node("test:host:c").is_none());
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);
        assert_eq!(e.node(ROOT).unwrap().state, Done);
    }
}

#[test]
fn statusline_between_tool_result_and_close_preserves_both_updates() {
    for close in [
        SubagentFinished {
            child_id: "c".into(),
            ok: true,
        },
        SubagentsCleared,
    ] {
        let mut e = immediate();
        let mut child = signal("c", 1, TurnStarted);
        child.root_session_id = Some("r".into());
        e.apply(child, 1);
        root(
            &mut e,
            10,
            ToolFinished {
                tool_name: "manage_subagents".into(),
                tool_category: ToolCategory::Subagent,
                ok: true,
            },
        );
        let mut snapshot = signal("r", 20, status(None, true, 1));
        snapshot.pid = Some(42);
        e.apply(snapshot, 20);
        let events = e.apply(signal("r", 10, close), 21);
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            WatchEventKind::NodeRemoved { node_id, reason: RemovalReason::SessionEnded }
                if node_id == "test:host:c"
        )));
        assert!(e.node("test:host:c").is_none());
        let parent = e.node(ROOT).unwrap();
        assert_eq!(parent.active_subagents, 0);
        assert_eq!(parent.pid, Some(42));
        assert_eq!(parent.state, NeedsAttention);
        // The intervening snapshot remains the parent's observation watermark.
        assert!(e.apply(signal("r", 15, tool()), 22).is_empty());
    }
}

#[test]
fn explicit_close_blocks_late_child_hooks_snapshots_and_spawn_results() {
    for clear_all in [false, true] {
        let mut e = immediate();
        let mut child = signal("c", 1, TurnStarted);
        child.root_session_id = Some("r".into());
        e.apply(child.clone(), 1);
        let close = if clear_all {
            SubagentsCleared
        } else {
            SubagentFinished {
                child_id: "c".into(),
                ok: true,
            }
        };
        e.apply(signal("r", 2, close.clone()), 2);
        for (t, kind) in [
            (1, SessionStarted),
            (3, TurnStarted),
            (4, tool()),
            (5, stop()),
        ] {
            child.observed_at_ms = t;
            child.kind = kind;
            assert!(e.apply(child.clone(), 10).is_empty());
        }
        let mut snapshot = signal("c", 6, status(Some(Thinking), false, 0));
        snapshot.root_session_id = Some("r".into());
        assert!(e.apply(snapshot, 10).is_empty());
        assert!(
            e.apply(
                signal(
                    "r",
                    7,
                    SubagentSpawned {
                        child_id: "c".into(),
                        role_hint: None
                    }
                ),
                10
            )
            .is_empty()
        );
        let duplicate = e.apply(signal("r", 8, close), 10);
        assert!(!duplicate.iter().any(|e| matches!(
            e.kind,
            WatchEventKind::SubagentFinished { .. } | WatchEventKind::NodeRemoved { .. }
        )));
        assert_eq!(e.node_count(), 1);
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 0);

        // The closed key does not prevent a different child or provider from starting.
        child.session_id = "fresh".into();
        child.observed_at_ms = 9;
        child.kind = TurnStarted;
        e.apply(child.clone(), 11);
        assert_eq!(e.node(ROOT).unwrap().active_subagents, 1);
        child.session_id = "c".into();
        child.provider = "other".into();
        assert!(!e.apply(child, 12).is_empty());
    }
}

#[test]
fn reconcile_expires_closed_session_markers() {
    let mut e = Engine::new(EngineConfig {
        min_hold_ms: 0,
        remove_after_ms: 100,
        ..Default::default()
    });
    let mut child = signal("c", 1, TurnStarted);
    child.root_session_id = Some("r".into());
    e.apply(child.clone(), 1);
    e.apply(
        signal(
            "r",
            2,
            SubagentFinished {
                child_id: "c".into(),
                ok: true,
            },
        ),
        2,
    );
    e.reconcile(101, &MockPlatform::new("test"));
    child.observed_at_ms = 101;
    assert!(e.apply(child.clone(), 101).is_empty());
    e.reconcile(102, &MockPlatform::new("test"));
    child.observed_at_ms = 102;
    assert!(!e.apply(child, 102).is_empty());
    assert_eq!(e.node(ROOT).unwrap().active_subagents, 1);
}
