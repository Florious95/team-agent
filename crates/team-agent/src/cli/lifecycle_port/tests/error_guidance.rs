use super::super::errors::{error_next_action, error_value};

use crate::cli::guidance_oracle::{admitted_verbs, assert_admitted};

// Unified start contract: guidance names only admitted canonical commands.
#[track_caller]
fn assert_canonical_start(na: &str) {
    assert_admitted(na);
    assert!(
        admitted_verbs(na).iter().any(|verb| verb == "start"),
        "must steer to an admitted `team-agent start`: {na}"
    );
}

#[test]
fn start_agent_not_found_points_to_canonical_start() {
    // LifecycleError::RequirementUnmet("agent {id} not found") 经 to_string():
    // "agent start requirement unmet: agent foo not found".
    let msg = "agent start requirement unmet: agent foo not found";
    let na = error_next_action(msg).expect("not-found must carry next_action");
    assert_canonical_start(&na);
}

#[test]
fn add_agent_already_exists_points_to_canonical_start() {
    let msg = "agent start requirement unmet: agent id already exists: foo";
    let na = error_next_action(msg).expect("already-exists must carry next_action");
    assert_canonical_start(&na);
}

#[test]
fn unknown_worker_points_to_status() {
    let msg = "agent start requirement unmet: unknown worker agent id: ghost";
    let na = error_next_action(msg).expect("unknown worker must carry next_action");
    assert!(na.contains("status"), "must steer to status: {na}");
}

#[test]
fn unrelated_error_has_no_next_action() {
    assert_eq!(
        error_next_action("state persistence failed: disk full"),
        None
    );
}

#[test]
fn restart_missing_team_spec_does_not_point_to_add_agent() {
    // Live empty-workspace restart: error is missing spec/runtime, but the
    // workspace path commonly contains "team-agent", which the substring
    // "not found"+"agent" matcher treats as start-agent miss.
    let msg = "team select: active team spec not found: \
         input_workspace=/tmp/team-agent-live-missing \
         expected_runtime_dir=/tmp/team-agent-live-missing/.team/runtime";
    let na = error_next_action(msg).expect("missing spec must keep a recovery action");
    assert!(
        !na.contains("add-agent"),
        "must not steer restart-missing-spec to add-agent: {na}"
    );
    assert!(
        !na.contains("start-agent only starts an agent"),
        "must not reuse the start-agent miss copy: {na}"
    );
    assert_canonical_start(&na);
}

#[test]
fn restart_missing_spec_error_value_keeps_recovery_action() {
    let err = crate::lifecycle::LifecycleError::RequirementUnmet(
        "team select: active team spec not found: input_workspace=/tmp/team-agent-empty expected_runtime_dir=/tmp/team-agent-empty/.team/runtime"
            .to_string(),
    );
    let v = error_value(err);
    assert_eq!(v["ok"], serde_json::json!(false));
    let na = v["next_action"].as_str().unwrap_or("");
    assert_canonical_start(na);
    assert!(!na.contains("add-agent"), "must not attach add-agent: {v}");
}

#[test]
fn error_value_attaches_next_action_field() {
    let err = crate::lifecycle::LifecycleError::RequirementUnmet(
        "agent foo not found".to_string(),
    );
    let v = error_value(err);
    assert_eq!(v["ok"], serde_json::json!(false));
    assert_canonical_start(v["next_action"].as_str().unwrap_or(""));
}

#[test]
fn profile_not_found_preserves_error_without_agent_guidance() {
    let detail =
        "profile pi-default not found; run team-agent profile init pi-default --auth-mode subscription";
    let v = error_value(crate::lifecycle::LifecycleError::RequirementUnmet(
        detail.to_string(),
    ));
    let expected = format!("agent start requirement unmet: {detail}");
    assert_eq!(v["error"].as_str(), Some(expected.as_str()));
    assert!(
        v.get("next_action").is_none(),
        "profile missing must not suggest start-agent/add-agent: {v}"
    );
}
