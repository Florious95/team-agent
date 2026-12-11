//! Verify capture, attribution and bounded convergence through their observable results.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use crate::provider::{
    CaptureVia, CapturedSession, CapturedSessionCandidate, Confidence, Provider, ProviderAdapter,
    RolloutPath, SessionId,
};
use crate::session_capture::{
    capture_missing_provider_sessions_once, converge_missing_provider_sessions,
    test_support::CaptureCandidatesAdapter,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};
#[path = "../../../tests/support/hermetic.rs"]
mod hermetic_guard;
use hermetic_guard::HermeticTestEnv;

fn row(ws: &Path) -> Value {
    json!({"provider":"claude","status":"running","spawn_cwd":ws,"pane_id":"%2",
        "mcp_ready":true,"first_send_at":"2025-01-01T00:00:00Z"})
}

fn candidate(ws: &Path, id: &str, owner: Option<&str>) -> CapturedSessionCandidate {
    let path = ws.join(format!("{id}.jsonl"));
    std::fs::write(
        &path,
        b"{\"type\":\"user\",\"message\":{\"content\":\"hello\"}}\n",
    )
    .unwrap();
    CapturedSessionCandidate {
        captured: CapturedSession {
            session_id: Some(SessionId::new(id)),
            rollout_path: Some(RolloutPath::new(path)),
            captured_via: CaptureVia::FsWatch,
            attribution_confidence: Confidence::High,
            spawn_cwd: ws.into(),
        },
        embedded_agent_id: owner.map(str::to_owned),
        positive_agent_id_match: owner.is_some(),
        agent_path_match: false,
    }
}

fn adapters(
    map: BTreeMap<String, Vec<CapturedSessionCandidate>>,
) -> impl FnMut(Provider) -> Box<dyn ProviderAdapter> {
    move |provider| {
        Box::new(CaptureCandidatesAdapter::new(provider, None, "").with_candidates(map.clone()))
    }
}

#[test]
#[serial_test::serial(env)]
fn status_and_quick_start_surfaces_include_session_capture_completeness() {
    let env = HermeticTestEnv::enter("capture-readiness");
    let ws = env.workspace("project");
    let mut state = json!({"leader_receiver":{"status":"attached"},"agents":{"one":row(&ws)}});
    let pending = crate::cli::diagnose::wait_readiness(&state);
    assert_eq!(pending["all_spawned"], true, "{pending}");
    assert_eq!(pending["ready"], false);
    assert_eq!(pending["incomplete_session_capture_agents"], json!(["one"]));
    let transcript = candidate(&ws, "own-session", Some("one"));
    capture_missing_provider_sessions_once(
        &mut state,
        &mut adapters(BTreeMap::from([("one".into(), vec![transcript])])),
        true,
        0,
    )
    .unwrap();
    let ready = crate::cli::diagnose::wait_readiness(&state);
    assert_eq!(ready["ready"], true, "{ready}");
    assert_eq!(ready["session_capture_incomplete"], false);
    assert_eq!(ready["incomplete_session_capture_agents"], json!([]));
    std::fs::remove_file(ws.join("own-session.jsonl")).unwrap();
    assert_eq!(crate::cli::diagnose::wait_readiness(&state)["ready"], false);
}

#[test]
#[serial_test::serial(env)]
fn restart_session_convergence_deadline_is_configurable_and_bounded() {
    let env = HermeticTestEnv::enter("capture-budget");
    let ws = env.workspace("project");
    for budget in [Duration::ZERO, Duration::from_millis(40)] {
        let mut state = json!({"agents":{"one":row(&ws)}});
        let mut progress = Vec::new();
        let start = Instant::now();
        let result = converge_missing_provider_sessions(
            &mut state,
            &mut adapters(BTreeMap::new()),
            budget,
            Duration::from_millis(5),
            crate::lifecycle::restart::restart_required_missing_session_agent_ids,
            |p| {
                progress.push(p);
                Ok(())
            },
        )
        .unwrap();
        assert!(!result.converged);
        assert_eq!(result.missing, ["one"]);
        assert_eq!(result.deadline, budget);
        assert!(result.elapsed >= budget && start.elapsed() < Duration::from_secs(3));
        assert_eq!(progress.last().unwrap().deadline_ms, budget.as_millis());
        if budget.is_zero() {
            assert_eq!(progress.len(), 1)
        } else {
            assert!(progress.len() > 1)
        }
    }
}

#[test]
#[serial_test::serial(env)]
fn attribution_ambiguous_is_final_only_after_convergence_deadline() {
    let env = HermeticTestEnv::enter("capture-ambiguous");
    let ws = env.workspace("project");
    let mut state = json!({"agents":{"one":row(&ws)}});
    let mut scan = adapters(BTreeMap::from([(
        "one".into(),
        vec![candidate(&ws, "old-a", None), candidate(&ws, "old-b", None)],
    )]));
    let observed = capture_missing_provider_sessions_once(&mut state, &mut scan, false, 0).unwrap();
    assert_eq!(observed.candidate_count_by_agent["one"], 2);
    assert!(observed.assigned.is_empty());
    assert!(state["agents"]["one"]["session_id"].is_null());
    assert_ne!(state["agents"]["one"]["attribution_ambiguous"], true);
    let finalized = capture_missing_provider_sessions_once(&mut state, &mut scan, true, 0).unwrap();
    assert!(finalized.assigned.is_empty());
    assert_eq!(
        state["agents"]["one"]["attribution_ambiguous"], true,
        "{state}"
    );
    assert!(state["agents"]["one"]["session_id"].is_null());
}

#[test]
#[serial_test::serial(env)]
fn session_capture_enumerates_candidates_and_carries_per_agent_context_grep_guard() {
    let env = HermeticTestEnv::enter("capture-per-seat");
    let ws = env.workspace("project");
    let mut state = json!({"agents":{"one":row(&ws),"two":row(&ws)}});
    let mut scan = adapters(BTreeMap::from([
        (
            "one".into(),
            vec![
                candidate(&ws, "sibling", None),
                candidate(&ws, "first", Some("one")),
            ],
        ),
        (
            "two".into(),
            vec![
                candidate(&ws, "first", None),
                candidate(&ws, "sibling", Some("two")),
            ],
        ),
    ]));
    let report = capture_missing_provider_sessions_once(&mut state, &mut scan, true, 0).unwrap();
    assert_eq!(report.assigned.len(), 2, "{report:?}");
    for (agent, id) in [("one", "first"), ("two", "sibling")] {
        assert_eq!(state["agents"][agent]["session_id"], id);
        assert_eq!(
            state["agents"][agent]["rollout_path"],
            json!(ws.join(format!("{id}.jsonl")))
        );
    }
}
