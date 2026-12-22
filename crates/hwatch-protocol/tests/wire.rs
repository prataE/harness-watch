use hwatch_protocol::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn check<T: DeserializeOwned + Serialize>(expected: Value) -> T {
    let parsed: T = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), expected);
    parsed
}

#[test]
fn enum_spellings_and_unknown_reasons() {
    assert_eq!(
        check::<AgentState>(json!("needs_attention")),
        AgentState::NeedsAttention
    );
    assert_eq!(
        check::<SignalSource>(json!("statusline")),
        SignalSource::Statusline
    );
    assert_eq!(
        check::<ToolCategory>(json!("subagent")),
        ToolCategory::Subagent
    );
    assert_eq!(
        check::<TurnEndReason>(json!("user_canceled")),
        TurnEndReason::UserCanceled
    );
    assert_eq!(
        check::<AttentionReason>(json!("user_input")),
        AttentionReason::UserInput
    );
    assert_eq!(
        check::<RemovalReason>(json!("session_ended")),
        RemovalReason::SessionEnded
    );
    assert_eq!(
        serde_json::from_value::<TurnEndReason>(json!("future")).unwrap(),
        TurnEndReason::Unknown
    );
    assert_eq!(check::<TurnEndReason>(json!("other")), TurnEndReason::Other);
    assert_eq!(check::<ToolCategory>(json!("other")), ToolCategory::Other);
    assert_eq!(
        serde_json::from_value::<ToolCategory>(json!("future")).unwrap(),
        ToolCategory::Unknown
    );
    assert_eq!(
        serde_json::from_value::<RemovalReason>(json!("future")).unwrap(),
        RemovalReason::Unknown
    );
}

#[test]
fn future_enum_values_do_not_discard_a_frame() {
    let event: WatchEvent = serde_json::from_value(json!({
        "type":"attention.required","schema_version":1,"seq":7,"timestamp":"2026-12-22T08:17:00.500Z",
        "global_state":"future_state","global_stale":false,"primary_node_id":"agy:h:c",
        "node_id":"agy:h:c","reason":"future_reason"
    })).unwrap();
    assert_eq!(event.global_state, AgentState::Unknown);
    assert!(matches!(
        event.kind,
        WatchEventKind::AttentionRequired {
            reason: AttentionReason::Unknown,
            ..
        }
    ));
}

#[test]
fn nested_signal_kind_and_nullable_metadata() {
    let mut signal = json!({
        "schema_version":1, "provider":"agy", "source":"hook", "host":"desktop",
        "pid_namespace":"windows:example", "session_id":"s", "root_session_id":null,
        "parent_session_id":null, "pid":18420, "process_start_id":1766391000123_u64,
        "cwd_name":"project", "observed_at_ms":1766391420500_u64, "execution_num":null
    });
    for kind in [
        json!({"type":"session_started"}),
        json!({"type":"turn_started"}),
        json!({"type":"tool_started","tool_name":"read_file","tool_category":"read"}),
        json!({"type":"tool_finished","tool_name":"run_command","tool_category":"shell","ok":true}),
        json!({"type":"turn_finished","reason":"no_tool_call","has_error":false,"fully_idle":true,"continuation_active":false}),
        json!({"type":"subagent_spawned","child_id":"c","role_hint":null}),
        json!({"type":"subagent_finished","child_id":"c","ok":false}),
        json!({"type":"attention_required","reason":"approval"}),
        json!({"type":"status_snapshot","raw_state":null,"waiting_for_approval":false,"pending_input_count":2,"reported_subagent_count":1,"context_used_pct":12.5}),
    ] {
        signal["kind"] = kind;
        assert_eq!(check::<NormalizedSignal>(signal.clone()).model, None);
    }
}

#[test]
fn flat_event_envelope_for_snapshot_and_deltas() {
    let child = json!({
        "id":"agy:h:c","root_id":"agy:h:r","parent_id":null,"provider":"agy","host":"h",
        "pid_namespace":null,"pid":null,"cwd_name":null,"state":"tool_use","stale":false,
        "active_tool":{"name":"write_file","category":"edit"},"active_subagents":0,
        "updated_at":"2026-12-22T08:17:00.500Z"
    });
    assert_eq!(check::<AgentNode>(child.clone()).model, None);
    for mut event in [
        json!({"type":"snapshot","nodes":[child]}),
        json!({"type":"node.updated","node":child,"prev_state":"thinking"}),
        json!({"type":"subagent.spawned","root_id":"agy:h:r","parent_id":null,"child":child}),
        json!({"type":"subagent.finished","root_id":"agy:h:r","parent_id":null,"child_id":"agy:h:c","ok":true}),
        json!({"type":"attention.required","node_id":"agy:h:c","reason":"approval"}),
        json!({"type":"node.removed","node_id":"agy:h:c","reason":"process_exited"}),
    ] {
        let envelope = json!({"schema_version":1,"seq":42,"timestamp":"2026-12-22T08:17:00.500Z",
            "global_state":"delegating","global_stale":false,"primary_node_id":"agy:h:r"});
        event
            .as_object_mut()
            .unwrap()
            .extend(envelope.as_object().unwrap().clone());
        check::<WatchEvent>(event);
    }
}

#[test]
fn discovery_and_health() {
    assert_eq!((SCHEMA_VERSION, PROTOCOL_VERSION), (1, 1));
    let registry = check::<HubRegistry>(json!({
        "schema_version":1,"protocol_version":1,"binary_version":"0.1.0",
        "instance_id":"hub","pid":24100,"host":"127.0.0.1","port":49152,
        "started_at":"2026-12-22T08:15:00.000Z"
    }));
    let health = check::<HealthResponse>(json!({
        "protocol_version":1,"binary_version":"0.1.0","instance_id":"hub",
        "uptime_ms":12000,"node_count":2,"subscriber_count":1
    }));
    assert_eq!(health.instance_id, registry.instance_id);
}
