use super::super::quick_start_receipt::{compact_quick_start_value, quick_start_value};
use crate::cli::guidance::split_shell_argv;
use std::path::{Path, PathBuf};
use serde_json::{Value, json};

#[test]
fn quick_start_default_receipt_is_compact_but_detail_preserves_readiness() {
    let readiness = json!({
        "all_spawned": true,
        "all_workers_spawned": true,
        "all_attached_receiver": false,
        "attached_receiver": false,
        "leader_receiver_attached": false,
        "all_resumable_have_session": true,
        "all_resumable_agents_have_sessions": true,
        "ready": false,
        "state": "leader_bind_refused",
        "session_capture_complete": true,
        "session_capture_incomplete": false,
        "incomplete_session_capture_agents": [],
        "pending_session_agent_ids": [],
        "reason": "provider_unresolved",
        "next_action": "TEAM_AGENT_LEADER_PROVIDER names no known provider; unset it or set a known provider, then retry; do not run claim-leader"
    });
    let detail = json!({
        "ok": false,
        "status": "leader_bind_refused",
        "reason": "provider_unresolved",
        "ready": false,
        "session_name": "team-fresh",
        "next_actions": ["TEAM_AGENT_LEADER_PROVIDER names no known provider; unset it or set a known provider, then retry; do not run claim-leader"],
        "attach_commands": ["tmux attach"],
        "send_commands": ["team-agent send worker hi"],
        "agent_ids": ["worker"],
        "readiness": readiness.clone(),
        "worker_readiness": readiness,
        "dry_run": false
    });
    let mut default = detail.clone();
    compact_quick_start_value(&mut default);
    assert_eq!(default["status"], json!("leader_bind_refused"));
    assert_eq!(default["reason"], json!("provider_unresolved"));
    assert_eq!(
        default["next_actions"],
        json!(["TEAM_AGENT_LEADER_PROVIDER names no known provider; unset it or set a known provider, then retry; do not run claim-leader"])
    );
    assert_eq!(default["attach_commands"], json!(["tmux attach"]));
    assert_eq!(
        default["send_commands"],
        json!(["team-agent send worker hi"])
    );
    assert!(default.get("agent_ids").is_none());
    assert!(default.get("dry_run").is_none());
    assert_eq!(default["readiness"]["all_workers_spawned"], json!(true));
    assert_eq!(default["readiness"]["state"], json!("leader_bind_refused"));
    assert_eq!(
        default["readiness"]["next_action"],
        json!("TEAM_AGENT_LEADER_PROVIDER names no known provider; unset it or set a known provider, then retry; do not run claim-leader")
    );
    assert!(default["readiness"].get("all_spawned").is_none());
    assert!(default["readiness"].get("all_attached_receiver").is_none());
    assert!(default["readiness"]
        .get("leader_receiver_attached")
        .is_none());
    assert_eq!(
        default["worker_readiness"]["all_workers_spawned"],
        json!(true)
    );
    assert!(default["worker_readiness"].get("all_spawned").is_none());
    assert!(detail["readiness"].get("all_spawned").is_some());
    assert!(detail["worker_readiness"]
        .get("leader_receiver_attached")
        .is_some());
}

#[test]
fn issue337_partial_start_receipt_retains_workers_and_scoped_recovery() {
    let crate::lifecycle::QuickStartReport::Ready { launch, .. } = pending_tool_load_report() else { panic!() };
    let value = quick_start_value(crate::lifecycle::QuickStartReport::Partial {
        workspace: PathBuf::from("/owned/work space"),
        session_name: crate::transport::SessionName::new("team-demo"),
        launch, team: "demo".into(), error: "caller disappeared".into(),
        coordinator_state: "not_attempted".into(),
    });
    assert_eq!(value["status"], "partial");
    assert_eq!(value["effects"]["worker_panes_started"], json!(["worker"]));
    assert_eq!(value["effects"]["coordinator_start"], "not_attempted");
    assert_eq!(value["last_confirmed_effect"], "worker_panes_started");
    let recovery = value["recovery"].as_str().unwrap();
    let argv = split_shell_argv(recovery);
    assert!(argv.windows(2).any(|pair| pair == ["--workspace", "/owned/work space"]));
    assert!(argv.windows(2).any(|pair| pair == ["--team", "demo"]));
}

fn pending_tool_load_report() -> crate::lifecycle::QuickStartReport {
    crate::lifecycle::QuickStartReport::Ready {
        session_name: crate::transport::SessionName::new("team-demo"),
        launch: Box::new(crate::lifecycle::LaunchReport {
            session_name: crate::transport::SessionName::new("team-demo"),
            started: vec![crate::lifecycle::StartedAgent {
                agent_id: crate::model::ids::AgentId::new("worker"),
                start_mode: crate::lifecycle::StartMode::Fresh,
                target: "worker".to_string(),
                spawned_at: "2026-09-10T00:00:00Z".to_string(),
                session_id: None,
                rollout_path: None,
                pending_session_id: None,
                claude_config_dir: None,
                provider_projects_root: None,
                managed_mcp_config: false,
                pi_editor_generation: None,
            }],
            contract_started: Vec::new(),
            dry_run: false,
            tmux_endpoint: None,
            routes: Vec::new(),
            leader_receiver_attached: true,
            leader_bind_stage: None,
            leader_bind_reason: None,
            session_capture_incomplete_agents: Vec::new(),
        }),
        next_actions: Vec::new(),
        attach_commands: Vec::new(),
        worker_readiness: crate::lifecycle::QuickStartReadiness::PendingToolLoad,
        team: "team-demo".to_string(),
    }
}

#[test]
fn contract_start_receipts_join_summary_without_bypassing_leader_binding() {
    for (legacy, contract) in [(false, true), (true, true), (true, false), (false, false)] {
        for bound in [false, true] {
            let mut report = pending_tool_load_report();
            let crate::lifecycle::QuickStartReport::Ready { launch, .. } = &mut report else {
                panic!("ready fixture required");
            };
            if !legacy {
                launch.started.clear();
            }
            if contract {
                launch
                    .contract_started
                    .push(crate::model::ids::AgentId::new("kiro-worker"));
            }
            launch.leader_receiver_attached = bound;
            launch.leader_bind_stage = (!bound).then(|| "caller_pane".into());
            launch.leader_bind_reason = (!bound).then(|| "caller_pane_missing".into());
            assert_eq!(launch.started.len(), usize::from(legacy));
            let expected: Vec<_> = [(legacy, "worker"), (contract, "kiro-worker")]
                .into_iter()
                .filter_map(|(started, id)| started.then_some(id))
                .collect();
            let value = quick_start_value(report);
            assert_eq!(value["agent_ids"], json!(expected));
            assert_eq!(
                value["readiness"]["all_workers_spawned"],
                json!(legacy || contract)
            );
            assert_eq!(value["readiness"]["all_spawned"], json!(legacy || contract));
            assert_eq!(value["readiness"]["leader_receiver_attached"], json!(bound));
            assert_eq!(value["ok"], json!((legacy || contract) && bound));
            assert_eq!(value["ready"], json!((legacy || contract) && bound));
            if !bound {
                assert_eq!(value["status"], "leader_binding_incomplete");
                assert_eq!(value["reason"], "caller_pane_missing");
            } else {
                assert_eq!(value["status"], "pending_tool_load");
            }
            let mut compact = value.clone();
            compact_quick_start_value(&mut compact);
            assert_eq!(
                compact["worker_readiness"]["all_workers_spawned"],
                json!(legacy || contract)
            );
            assert_eq!(compact["ready"], value["ready"]);
        }
    }
}

#[test]
fn pending_tool_load_success_output_explains_bound_send_without_doctor() {
    let value = quick_start_value(pending_tool_load_report());
    assert_eq!(
        value.get("summary").and_then(Value::as_str),
        Some("team started; leader bound; send a task next (worker tool load unverified): team-demo")
    );
    assert_eq!(
        value.get("reason").and_then(Value::as_str),
        Some("team started; leader bound; send a task next (worker tool load unverified)")
    );
    assert_eq!(
        value.get("status").and_then(Value::as_str),
        Some("pending_tool_load")
    );
    assert_eq!(value.get("ready").and_then(Value::as_bool), Some(true));
    assert!(value
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.contains("doctor")));
}

#[test]
#[serial_test::serial(env)]
fn existing_runtime_producer_scopes_send_team() {
    let _hermetic = crate::cli::hermetic_test_support::HermeticTestEnv::enter_with_leader(
        "quick-start-value-existing-runtime",
    );
    let root = std::env::temp_dir().join(format!(
        "ta-n5-prod-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let team_dir = root.join("teamdir");
    std::fs::create_dir_all(team_dir.join("agents")).unwrap();
    std::fs::write(
        team_dir.join("TEAM.md"),
        "---\nname: quickteam\nobjective: Quick start.\nprovider: codex\n---\n\nQuick-start team.\n",
    )
    .unwrap();
    std::fs::write(
        team_dir.join("agents").join("implementer.md"),
        "---\nname: implementer\nrole: Implementation Engineer\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nImplement bounded tasks.\n",
    )
    .unwrap();
    crate::cli::hermetic_test_support::seed_in_process_coordinator(&root);
    let transport = crate::transport::test_support::OfflineTransport::new();
    let first = crate::lifecycle::quick_start_with_transport(
        &team_dir,
        Some("from-name"),
        true,
        None,
        &transport,
    )
    .expect("first quick-start");
    let crate::lifecycle::QuickStartReport::Ready {
        team: ready_team, ..
    } = &first
    else {
        panic!("first producer must return Ready; got {first:?}");
    };
    assert_eq!(ready_team, "from-name");
    let ready_command = crate::cli::guidance::send_command(
        "implementer",
        &team_dir,
        Some(ready_team.as_str()),
    )
    .expect("Ready send_command");
    assert_eq!(
        crate::cli::guidance::split_shell_argv(&ready_command),
        vec![
            "team-agent".to_string(),
            "send".to_string(),
            "implementer".to_string(),
            "Complete the task and reply to the leader.".to_string(),
            "--workspace".to_string(),
            team_dir.to_string_lossy().into_owned(),
            "--team".to_string(),
            "from-name".to_string(),
        ]
    );
    let report = crate::lifecycle::quick_start_with_transport(
        &team_dir,
        Some("from-name"),
        true,
        None,
        &transport,
    )
    .expect("second quick-start");
    let crate::lifecycle::QuickStartReport::ExistingRuntime {
        team: canonical,
        agent_ids,
        ..
    } = &report
    else {
        panic!("producer must return ExistingRuntime; got {report:?}");
    };
    assert_eq!(canonical.as_deref(), Some("from-name"));
    assert!(agent_ids.iter().any(|id| id == "implementer"));
    let mut value = quick_start_value(report);
    crate::cli::guidance::append_send_guidance(&mut value, &team_dir, None);
    let command = value
        .pointer("/send_commands/0")
        .and_then(Value::as_str)
        .expect("producer send_commands");
    assert_eq!(
        crate::cli::guidance::split_shell_argv(command),
        vec![
            "team-agent".to_string(),
            "send".to_string(),
            "implementer".to_string(),
            "Complete the task and reply to the leader.".to_string(),
            "--workspace".to_string(),
            team_dir.to_string_lossy().into_owned(),
            "--team".to_string(),
            "from-name".to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn existing_runtime_json_includes_canonical_team_and_agent_ids() {
    let value = quick_start_value(crate::lifecycle::QuickStartReport::ExistingRuntime {
        team: Some("from-spec".to_string()),
        session_name: Some(crate::transport::SessionName::new("team-from-spec")),
        state_path: Some(PathBuf::from("/tmp/state.json")),
        next_actions: vec!["restart".to_string()],
        attach_commands: Vec::new(),
        agent_ids: vec!["sol".to_string(), "luna".to_string()],
    });
    assert_eq!(value.get("team").and_then(Value::as_str), Some("from-spec"));
    assert_eq!(
        value
            .get("agent_ids")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>()),
        Some(vec!["sol", "luna"])
    );
}

#[test]
fn existing_runtime_json_includes_attach_commands() {
    let value = quick_start_value(crate::lifecycle::QuickStartReport::ExistingRuntime {
        team: Some("teamA".to_string()),
        session_name: Some(crate::transport::SessionName::new("team-teamA")),
        state_path: Some(PathBuf::from("/tmp/state.json")),
        next_actions: vec!["restart".to_string()],
        attach_commands: vec![
            "tmux -S /tmp/tmux-501/ta-test attach -t team-teamA:worker".to_string()
        ],
        agent_ids: vec!["worker".to_string()],
    });
    assert_eq!(
        value.pointer("/attach_commands/0").and_then(Value::as_str),
        Some("tmux -S /tmp/tmux-501/ta-test attach -t team-teamA:worker"),
        "B-2: ExistingRuntime JSON must preserve attach_commands instead of only next_actions; value={value}"
    );
    assert_eq!(
        value.get("reminder").and_then(Value::as_str),
        Some(crate::cli::QUICK_START_REMINDER)
    );
}

#[test]
fn existing_runtime_send_guidance_does_not_pair_alice_with_bob() {
    let mut value =
        quick_start_value(crate::lifecycle::QuickStartReport::ExistingRuntime {
            team: Some("bob".to_string()),
            session_name: Some(crate::transport::SessionName::new("team-bob")),
            state_path: Some(PathBuf::from("/tmp/state.json")),
            next_actions: vec!["restart".to_string()],
            attach_commands: Vec::new(),
            agent_ids: vec!["bob".to_string()],
        });
    crate::cli::guidance::append_send_guidance(
        &mut value,
        Path::new("/tmp/ws"),
        Some("bob"),
    );
    let command = value
        .pointer("/send_commands/0")
        .and_then(Value::as_str)
        .expect("bob send command");
    let argv = crate::cli::guidance::split_shell_argv(command);
    assert_eq!(argv.get(2).map(String::as_str), Some("bob"));
    assert_eq!(
        argv.iter()
            .position(|item| item == "--team")
            .and_then(|i| argv.get(i + 1))
            .map(String::as_str),
        Some("bob")
    );
    assert!(!argv.iter().any(|item| item == "alice"));
}

#[test]
fn preflight_blocked_json_includes_empty_attach_commands() {
    let value = quick_start_value(crate::lifecycle::QuickStartReport::PreflightBlocked {
        summary: "blocked".to_string(),
        blockers: vec!["missing TEAM.md".to_string()],
        next_actions: vec!["fix preflight blockers".to_string()],
        attach_commands: Vec::new(),
    });
    assert_eq!(
        value.get("attach_commands").and_then(Value::as_array).map(Vec::len),
        Some(0),
        "B-2: PreflightBlocked JSON must include attach_commands: [] for schema parity with Ready/Restart; value={value}"
    );
}
