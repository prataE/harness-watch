use hwatch_connectors::*;
use hwatch_protocol::{AgentState, NormalizedSignalKind as Kind, ToolCategory, TurnEndReason};
use serde_json::json;
#[test]
fn hook_metadata_only() {
    let raw = json!({"modelName":"gemini-helium-high","conversationId":"child","rootConversationId":"root","cwd":"C:\\secret\\repo\\","toolCall":{"name":"run_command","args":{"value":"secret"}},"hookEventName":"PostToolUse","error":"secret"});
    let signals = Agy
        .parse_hook(None, &raw.to_string(), &ParseContext::default())
        .unwrap();
    let s = &signals[0];
    assert_eq!(s.root_session_id.as_deref(), Some("root"));
    assert_eq!(s.parent_session_id, None);
    assert_eq!(s.model.as_deref(), Some("gemini-helium-high"));
    assert_eq!(s.cwd_name.as_deref(), Some("repo"));
    assert!(!serde_json::to_string(s).unwrap().contains("secret"));
    assert!(matches!(
        s.kind,
        Kind::ToolFinished {
            tool_category: ToolCategory::Shell,
            ok: false,
            ..
        }
    ));
}
#[test]
fn hooks_and_stop() {
    let raw = json!({"conversationId":"root","rootConversationId":"root","toolCall":{"name":"read_file"},"terminationReason":"USER_CANCELED","executionNum":"0","fullyIdle":true,"continuationActive":false,"error":"details"});
    let parse = |name| {
        Agy.parse_hook(Some(name), &raw.to_string(), &ParseContext::default())
            .unwrap()
            .remove(0)
    };
    assert_eq!(parse("SessionStart").kind, Kind::SessionStarted);
    assert_eq!(parse("PreInvocation").kind, Kind::TurnStarted);
    assert!(matches!(
        parse("PreToolUse").kind,
        Kind::ToolStarted {
            tool_category: ToolCategory::Read,
            ..
        }
    ));
    assert!(matches!(
        parse("PostInvocation").kind,
        Kind::TurnFinished {
            fully_idle: false,
            ..
        }
    ));
    let stop = parse("Stop");
    assert_eq!(stop.root_session_id, None);
    assert_eq!(stop.execution_num, Some(0));
    assert_eq!(
        stop.kind,
        Kind::TurnFinished {
            reason: TurnEndReason::UserCanceled,
            has_error: true,
            fully_idle: true,
            continuation_active: false
        }
    );
}
#[test]
fn snapshots_require_identity_and_approval_evidence() {
    let ctx = ParseContext::default();
    assert!(
        Agy.parse_statusline(r#"{"conversation_id":" ","session_id":""}"#, &ctx)
            .unwrap()
            .is_empty()
    );
    for (state, expected) in [
        ("waiting", None),
        ("unknown", None),
        ("idle", Some(AgentState::Idle)),
        ("running", Some(AgentState::Thinking)),
        ("thinking", Some(AgentState::Thinking)),
        ("streaming", Some(AgentState::Thinking)),
        ("working", Some(AgentState::Thinking)),
        ("tool_use", Some(AgentState::ToolUse)),
    ] {
        let raw = json!({"agent_state":state,"session_id":"s","conversation_id":"","pending_input_count":2,"unknown":true,"subagents":[{"state":"running"},{"state":"COMPLETED"},{"state":"error"}]});
        let s = Agy
            .parse_statusline(&raw.to_string(), &ctx)
            .unwrap()
            .remove(0);
        assert_eq!(s.session_id, "s");
        assert_eq!(
            s.kind,
            Kind::StatusSnapshot {
                raw_state: expected,
                waiting_for_approval: false,
                pending_input_count: 2,
                reported_subagent_count: 1,
                context_used_pct: None
            }
        );
    }
    for key in ["waiting_for_approval", "tool_confirmation_pending"] {
        let raw = json!({(key):true,"conversation_id":"c","agent_state":"waiting"});
        assert!(matches!(
            Agy.parse_statusline(&raw.to_string(), &ctx).unwrap()[0].kind,
            Kind::StatusSnapshot {
                waiting_for_approval: true,
                ..
            }
        ));
    }
}
#[test]
fn tool_categories() {
    for (name, category) in [
        ("read_resource", ToolCategory::Read),
        ("edit_file", ToolCategory::Edit),
        ("mcp__fastsh__run", ToolCategory::Shell),
        ("grep", ToolCategory::Search),
        ("invoke_subagent", ToolCategory::Subagent),
        ("unknown", ToolCategory::Other),
    ] {
        assert_eq!(Agy.map_tool_category(name), category)
    }
}

#[test]
fn official_limits() {
    for (reason, expected) in [
        ("MAX_INVOCATIONS", TurnEndReason::StepLimit),
        ("MAX_FORCED_INVOCATIONS", TurnEndReason::StepLimit),
        ("MAX_TOKEN_BUDGET_EXCEEDED", TurnEndReason::BudgetExhausted),
    ] {
        let raw = json!({"conversationId":"s","terminationReason":reason,"fullyIdle":true});
        let s = Agy
            .parse_hook(Some("Stop"), &raw.to_string(), &ParseContext::default())
            .unwrap();
        assert!(matches!(s[0].kind,Kind::TurnFinished{reason, ..} if reason==expected));
    }
}
#[test]
fn rollback_preserves_bytes_on_late_conflict() {
    use hwatch_platform::{NativePlatform, PathsProvider, mock::MockPlatform};
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut p = MockPlatform::new(root.join("data"));
    p.config_dirs.insert("agy".into(), root.into());
    let native = NativePlatform::from_home(Some(root.into())).unwrap();
    let settings = root.join("antigravity-cli/settings.json");
    let hooks = root.join("config/hooks.json");
    let original = b"\xef\xbb\xbf{\"statusLine\":{\"command\":\"original\"}}\r\n";
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::create_dir_all(p.data_dir()).unwrap();
    fs::write(&settings, original).unwrap();
    let plan = Agy
        .build_install_plan(
            &p,
            &native,
            &root.join("hwatch"),
            &InstallOptions::default(),
        )
        .unwrap();
    fs::write(p.install_state_path(), r#"{"external":1}"#).unwrap();
    assert!(plan.apply().is_err());
    assert_eq!(fs::read(&settings).unwrap(), original);
    assert!(!hooks.exists());
    assert!(!p.chains_config_path().exists());
    assert_eq!(
        fs::read_to_string(p.install_state_path()).unwrap(),
        r#"{"external":1}"#
    );
}

#[test]
fn foreign_hwatch_is_chained_and_restored() {
    use hwatch_platform::{NativePlatform, PathsProvider, mock::MockPlatform};
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut paths = MockPlatform::new(root.join("data"));
    paths.config_dirs.insert("agy".into(), root.into());
    let native = NativePlatform::from_home(Some(root.into())).unwrap();
    let bin = paths.shared_bin_dir().join("hwatch.exe");
    let foreign = root.join("other app").join("hwatch.exe");
    for file in [&bin, &foreign] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"").unwrap();
    }
    let settings = root.join("antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let cmd = format!("\"{}\" shim agy statusline", foreign.display());
    let original = json!({"statusLine":{"command":cmd}});
    fs::write(&settings, original.to_string()).unwrap();
    let apply = |uninstall| {
        Agy.build_install_plan(
            &paths,
            &native,
            &bin,
            &InstallOptions {
                uninstall,
                ..Default::default()
            },
        )
        .unwrap()
        .apply()
        .unwrap()
    };
    apply(false);
    assert_eq!(
        chain_command(&paths, "agy-default").unwrap().as_deref(),
        Some(cmd.as_str())
    );
    assert!(!repair_agy(&paths, &native, &bin).unwrap());
    apply(true);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&settings).unwrap()).unwrap(),
        original
    );
    apply(false);
    fs::write(&settings, original.to_string()).unwrap();
    apply(true);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&settings).unwrap()).unwrap(),
        original
    );
}

#[test]
fn uninstall_after_probe_removal() {
    use hwatch_platform::{NativePlatform, PathsProvider, mock::MockPlatform};
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home with spaces");
    let mut paths = MockPlatform::new(home.join(".harness-watch"));
    paths
        .config_dirs
        .insert("agy".into(), home.join("config-root"));
    let native = NativePlatform::from_home(Some(home.clone())).unwrap();
    let bin = paths
        .shared_bin_dir()
        .join(format!("hwatch{}", std::env::consts::EXE_SUFFIX));
    let settings = home.join("config-root/antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::create_dir_all(paths.shared_bin_dir()).unwrap();
    let original = json!({"statusLine":{"command":"original"}});
    let install = |uninstall| {
        Agy.build_install_plan(
            &paths,
            &native,
            &bin,
            &InstallOptions {
                uninstall,
                ..Default::default()
            },
        )
        .unwrap()
        .apply()
        .unwrap()
    };
    let read = |p: &std::path::Path| {
        serde_json::from_slice::<serde_json::Value>(&fs::read(p).unwrap()).unwrap()
    };
    for external in [false, true] {
        fs::write(&bin, b"").unwrap();
        fs::write(&settings, original.to_string()).unwrap();
        install(false);
        let managed = read(&settings);
        let record = read(&paths.install_state_path());
        fs::remove_file(&bin).unwrap();
        let changed = json!({"statusLine":{"command":"other plugin"}});
        if external {
            fs::write(&settings, changed.to_string()).unwrap();
        }
        install(true);
        if external {
            assert_eq!(read(&settings), changed);
            assert_eq!(read(&paths.chains_config_path())["agy-default"], "original");
        } else {
            assert_eq!(read(&settings), original);
            assert!(
                read(&paths.chains_config_path())
                    .get("agy-default")
                    .is_none()
            );
        }
        assert_eq!(
            record["agy"]["statusline_command"],
            managed["statusLine"]["command"]
        );
    }
}

#[test]
fn statusline_model_priority() {
    for (id, display, expected) in [
        ("id", "name", Some("id")),
        (" ", "name", Some("name")),
        ("", " ", None),
    ] {
        let raw = json!({"conversation_id":"s","agent_state":"thinking","model":{"id":id,"display_name":display}});
        let signals = Agy
            .parse_statusline(&raw.to_string(), &ParseContext::default())
            .unwrap();
        assert_eq!(signals[0].model.as_deref(), expected);
    }
}

#[test]
fn successful_tool_results_append_child_lifecycle_signals() {
    let ctx = ParseContext {
        observed_at_ms: 42,
        ..Default::default()
    };
    let parse = |call, error| {
        let raw = json!({"conversationId":"r","toolCall":call,"result":"Created the following subagent:\n{\"conversationId\":\"c\"}\n","error":error});
        let signals = Agy
            .parse_hook(Some("PostToolUse"), &raw.to_string(), &ctx)
            .unwrap();
        assert!(
            signals
                .iter()
                .all(|s| s.observed_at_ms == 42 && s.source == hwatch_protocol::SignalSource::Hook)
        );
        assert!(matches!(signals[0].kind, Kind::ToolFinished { .. }));
        signals
            .into_iter()
            .skip(1)
            .map(|s| s.kind)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        parse(
            json!({"name":"invoke_subagent","args":{"Role":"research"}}),
            ""
        ),
        [Kind::SubagentSpawned {
            child_id: "c".into(),
            role_hint: Some("research".into())
        }]
    );
    let kill = json!({"name":"manage_subagents","args":{"Action":"kill","ConversationIds":["c"," ",null,"d"]}});
    assert!(parse(kill.clone(), "failed").is_empty());
    assert_eq!(
        parse(kill, ""),
        ["c", "d"].map(|id| Kind::SubagentFinished {
            child_id: id.into(),
            ok: true
        })
    );
    assert_eq!(
        parse(
            json!({"name":"manage_subagents","args":{"Action":"kill_all"}}),
            ""
        ),
        [Kind::SubagentsCleared]
    );
}
