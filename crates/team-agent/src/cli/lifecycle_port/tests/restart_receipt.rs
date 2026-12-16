use super::super::restart_receipt::{append_restart_binding_guidance, compact_restart_value, restart_value};
use std::path::Path;
use serde_json::{Value, json};

#[test]
fn restarted_json_ok_follows_bind_status() {
    let coordinator = crate::lifecycle::CoordinatorStartSummary {
        ok: true,
        status: "started".to_string(),
        pid: None,
        binary_path: None,
        binary_version: None,
        rotation_reason: None,
        binary_identity_relation: "same".to_string(),
    };
    let value = restart_value(
        crate::lifecycle::RestartReport::Restarted {
            session_name: crate::transport::SessionName::new("s"),
            agents: Vec::new(),
            coordinator_started: true,
            coordinator: coordinator.clone(),
            next_actions: Vec::new(),
            attach_commands: Vec::new(),
            attach_window_failures: None,
            leader_bind_ok: true,
            leader_bind_reason: None,
        },
        None,
    );
    assert_eq!(value.get("ok").and_then(Value::as_bool), Some(true));
    let incomplete = restart_value(
        crate::lifecycle::RestartReport::Restarted {
            session_name: crate::transport::SessionName::new("s"),
            agents: Vec::new(),
            coordinator_started: true,
            coordinator,
            next_actions: Vec::new(),
            attach_commands: Vec::new(),
            attach_window_failures: None,
            leader_bind_ok: false,
            leader_bind_reason: Some("leader_registry_index_missing".to_string()),
        },
        None,
    );
    assert_eq!(incomplete.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(incomplete["status"], "restarted_binding_pending");
    assert_eq!(incomplete["leader_bind_ok"], false);
    assert_eq!(
        incomplete.get("reason").and_then(Value::as_str),
        Some("leader_registry_index_missing")
    );
}

#[test]
fn restart_binding_guidance_preserves_success_and_ownership_refusals() {
    for (reason, ok) in [
        ("leader_pane_validation_failed", true),
        ("owner_conflict", false),
        ("previous_owner_alive_refused", false),
        ("force_confirm_required", false),
        ("caller_not_leader_shaped", false),
    ] {
        let mut value = restart_value(crate::lifecycle::RestartReport::Restarted {
            session_name: crate::transport::SessionName::new("s"),
            agents: vec![],
            coordinator_started: false,
            coordinator: crate::lifecycle::CoordinatorStartSummary {
                ok: true, status: "not_required".into(), pid: None,
                binary_path: None, binary_version: None, rotation_reason: None,
                binary_identity_relation: "not_applicable".into(),
            },
            next_actions: vec![], attach_commands: vec![], attach_window_failures: None,
            leader_bind_ok: false, leader_bind_reason: Some(reason.into()),
        }, Some("research"));
        append_restart_binding_guidance(&mut value, Path::new("/work space/it's A"), Some("research"));
        assert_eq!(value["ok"], ok);
        assert_eq!(value["leader_bind_reason"], reason);
        assert_eq!(value["warnings"][0]["code"], reason);
        assert_eq!(value["next_actions"][0], crate::cli::leader_claim_action(Path::new("/work space/it's A"), Some("research")));
        assert!(!value.to_string().contains("--confirm"));
        assert!(!value.to_string().contains("leader_registry_index_missing"));
    }
}

#[test]
fn partial_json_exposes_leader_bind_ok() {
    let value = restart_value(
        crate::lifecycle::RestartReport::Partial {
            session_name: crate::transport::SessionName::new("s"),
            agents: Vec::new(),
            failed_agents: Vec::new(),
            coordinator_started: true,
            coordinator: crate::lifecycle::CoordinatorStartSummary {
                ok: true,
                status: "started".to_string(),
                pid: None,
                binary_path: None,
                binary_version: None,
                rotation_reason: None,
                binary_identity_relation: "same".to_string(),
            },
            next_actions: Vec::new(),
            attach_commands: Vec::new(),
            attach_window_failures: Some(json!({"registry_maintain_failed": true})),
            leader_bind_ok: false,
            leader_bind_reason: Some("leader_registry_maintain_failed".to_string()),
        },
        None,
    );
    assert_eq!(value.get("ok").and_then(Value::as_bool), Some(false));
    assert_eq!(
        value.get("leader_bind_ok").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        value.get("leader_bind_reason").and_then(Value::as_str),
        Some("leader_registry_maintain_failed")
    );
    assert_eq!(
        value
            .pointer("/attach_window_failures/registry_maintain_failed")
            .and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn restart_default_receipt_is_compact_but_detail_preserves_coordinator() {
    let detail = json!({
        "ok": false,
        "status": "partial",
        "reason": "restart_agent_failed",
        "failed_agents": [{"agent_id": "worker", "error": "spawn failed"}],
        "next_actions": ["team-agent agent reset worker --discard-session"],
        "attach_commands": [],
        "coordinator": {"status": "running", "transport": "default"}
    });
    let mut default = detail.clone();
    compact_restart_value(&mut default);
    assert_eq!(default["status"], json!("partial"));
    assert_eq!(default["reason"], json!("restart_agent_failed"));
    assert_eq!(
        default["next_actions"],
        json!(["team-agent agent reset worker --discard-session"])
    );
    assert!(default.get("coordinator").is_none());
    assert!(detail.get("coordinator").is_some());
}

#[test]
fn restart_json_includes_harness_reminder() {
    // Check the same refusal, now without a generic reminder.
    let value = restart_value(
        crate::lifecycle::RestartReport::RefusedResumeAtomicity {
            unresumable: Vec::new(),
            allow_fresh: false,
            error: "resume refused".to_string(),
        },
        None,
    );

    assert_eq!(value["ok"], false);
    assert_eq!(value["status_class"], "refused_resume_atomicity");
    assert!(value["error"]
        .as_str()
        .is_some_and(|s| s.starts_with("resume refused ")));
    assert!(value.get("reminder").is_none());
}
