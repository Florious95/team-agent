//! E2E-AGENT-006 Fork-agent refuses a provider without a verified native fork.
//!
//! Fake provider workers have no native session fork. A reported success, a
//! refusal without the reason and a half-created target all fail.

use crate::framework::*;

#[test]
fn agent_006_fork_agent_reports_success_or_explicit_refusal() {
    let team_id = "agent006";
    let ws = TestWorkspace::new(team_id).with_fake_spec(&["a"]);
    let qs = quick_start_fake(&ws, team_id);
    assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);

    let out = run_ta(
        &ws,
        &[
            "fork-agent",
            "a",
            "--as",
            "forked",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--no-display",
            "--json",
        ],
    );
    let j = out.json();
    let state = ws.read_state();
    assert_eq!(
        j.pointer("/ok").and_then(|v| v.as_bool()),
        Some(false),
        "a fake worker must not fork; got {j}"
    );
    let error = j
        .pointer("/error")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(
        error.contains("fake native session fork is unverified"),
        "fork refusal should name the unverified native fork; got {j}"
    );
    assert!(
        !state_has_agent(&state, "forked"),
        "refused fork must not leave forked agent in state"
    );

    let _ = run_ta(
        &ws,
        &[
            "stop",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--json",
        ],
    );
}
