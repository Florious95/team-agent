//! P0-H3-1 RED (INC-1b, INC-1d). Contract (L2 `the-start-receipt-states-what-
//! was-spawned-and-whether-the-leader-is-bound`, maintainer decision D9-d):
//! capture completeness counts only teammates that have interacted. When none
//! qualifies, `session_capture_complete` is null with
//! `session_capture: "not_applicable"` and `session_capture_checked: 0`, never
//! true; `all_resumable_agents_have_sessions` and `all_resumable_have_session`
//! are not true either; `pending_tool_load` stays the headline. A creation
//! step's mode names the session mode it applied (`fresh` for newly spawned
//! teammates), never `unknown` — witnessed through the shipped entry by
//! `tests/start_receipt_creation_mode_red.rs`.

use super::super::quick_start_receipt::quick_start_value;
use serde_json::{json, Value};

fn fresh_seat(id: &str) -> crate::lifecycle::StartedAgent {
    crate::lifecycle::StartedAgent {
        agent_id: crate::model::ids::AgentId::new(id),
        start_mode: crate::lifecycle::StartMode::Fresh,
        target: id.to_string(),
        spawned_at: "2026-12-02T00:00:00Z".to_string(),
        session_id: None,
        rollout_path: None,
        pending_session_id: Some(crate::provider::SessionId(format!("pending-{id}"))),
        claude_config_dir: None,
        provider_projects_root: None,
        managed_mcp_config: false,
        pi_editor_generation: None,
    }
}

/// A brand-new team: two seats spawned fresh by this creation, the leader
/// bound, no seat has had a first turn, so no seat is checked for capture.
fn fresh_team_report(incomplete: Vec<String>) -> crate::lifecycle::QuickStartReport {
    crate::lifecycle::QuickStartReport::Ready {
        session_name: crate::transport::SessionName::new("team-fresh"),
        launch: Box::new(crate::lifecycle::LaunchReport {
            session_name: crate::transport::SessionName::new("team-fresh"),
            started: vec![fresh_seat("alpha"), fresh_seat("beta")],
            contract_started: Vec::new(),
            dry_run: false,
            tmux_endpoint: None,
            routes: Vec::new(),
            leader_receiver_attached: true,
            leader_bind_stage: None,
            leader_bind_reason: None,
            session_capture_incomplete_agents: incomplete,
        }),
        next_actions: Vec::new(),
        attach_commands: Vec::new(),
        worker_readiness: crate::lifecycle::QuickStartReadiness::PendingToolLoad,
        team: "current".to_string(),
    }
}

#[test]
fn inc1b_fresh_team_with_no_interacted_seat_reports_capture_not_applicable_never_complete() {
    let value = quick_start_value(fresh_team_report(Vec::new()));
    assert_eq!(value["ok"], json!(true), "pending_tool_load start stays ok; value={value}");
    for block in ["readiness", "worker_readiness"] {
        let r: &Value = &value[block];
        assert_eq!(r["state"], json!("pending_tool_load"), "INC-1b {block}: headline; {r}");
        assert_eq!(r["ready"], json!(true), "INC-1b {block}: ready unchanged; {r}");
        assert!(
            r["session_capture_complete"].is_null(),
            "INC-1b/D9-d {block}: with no interacted seat checked, session_capture_complete is null, \
             never true; {r}"
        );
        assert_eq!(
            r["session_capture"],
            json!("not_applicable"),
            "INC-1b/D9-d {block}: session_capture names not_applicable when no seat qualifies; {r}"
        );
        assert_eq!(
            r["session_capture_checked"],
            json!(0),
            "INC-1b/D9-d {block}: session_capture_checked counts the checked seats (0); {r}"
        );
        for key in ["all_resumable_agents_have_sessions", "all_resumable_have_session"] {
            assert_ne!(
                r[key],
                json!(true),
                "INC-1b/D9-d {block}: `{key}` is not true when no seat was checked; {r}"
            );
        }
    }
}

#[test]
fn inc1b_control_an_interacted_seat_without_capture_still_reports_incomplete() {
    let value = quick_start_value(fresh_team_report(vec!["alpha".into()]));
    let r = &value["worker_readiness"];
    assert_eq!(value["ok"], json!(false), "{value}");
    assert_eq!(r["state"], json!("session_capture_incomplete"), "{r}");
    assert_eq!(r["session_capture_complete"], json!(false), "{r}");
    assert_eq!(r["incomplete_session_capture_agents"], json!(["alpha"]), "{r}");
}
