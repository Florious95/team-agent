//! E2E-REST-014 Multi-team selector.
//!
//! Two teams in the same workspace; `restart --team <id>` targets only the
//! named team.
//!
//! Invariants:
//! - Quick-starting two team-ids in the same workspace yields a state with
//!   `teams.<a>` and `teams.<b>` (or, less strictly, the `--team` selector
//!   round-trips through the JSON).
//! - `restart --team <id> --allow-fresh --json` returns ok:true and the
//!   `session_name` in the JSON corresponds to `team-<id>`.

use crate::framework::*;

#[test]
fn rest_014_restart_team_selector_targets_named_team() {
    let ws = TestWorkspace::new("rest014").with_fake_spec(&["a"]);
    let ws_path = ws.path().to_str().unwrap();
    let team_a = "rest014a";
    let team_b = "rest014b";

    let qs_a = quick_start_fake(&ws, team_a);
    assert!(quick_start_workers_available(&qs_a), "qs a: {}", qs_a.stdout);
    let qs_b = quick_start_fake(&ws, team_b);
    assert!(quick_start_workers_available(&qs_b), "qs b: {}", qs_b.stdout);

    // Tear down both, then make only the selected team eligible for recovery.
    for team in [team_a, team_b] {
        park_team_panes_and_shutdown(
            &ws,
            team,
            &["stop", "--workspace", ws_path, "--team", team, "--json"],
        );
    }

    let other_team_before = ws.read_state()["teams"][team_b].clone();
    ws.seed_crashed_workers_for_restart(team_a, &["a"]);
    assert_eq!(ws.read_state()["teams"][team_b], other_team_before);

    // The same terminal owns both stopped teams. Only an explicit selector
    // resolves that ambiguity; an unscoped restart must leave both alone.
    let before = ws.read_state();
    let ambiguous = run_ta(&ws, &["restart", ws_path, "--allow-fresh", "--json"]);
    assert!(!ambiguous.is_success(), "{ambiguous:?}");
    assert_eq!(ambiguous.json()["ok"], false, "{ambiguous:?}");
    assert!(
        ["no team selected", "ambiguous", "multiple teams"]
            .iter()
            .any(|reason| ambiguous.stdout.contains(reason)),
        "unscoped restart must refuse to select a team: {ambiguous:?}"
    );
    assert_eq!(ws.read_state(), before);

    let out = run_ta(
        &ws,
        &[
            "restart",
            ws_path,
            "--team",
            team_a,
            "--allow-fresh",
            "--json",
        ],
    );
    let j = out.json();
    assert!(
        restart_rebuild_completed(&j),
        "restart --team must complete rebuild facts; json={j}"
    );
    let session_name = j
        .pointer("/session_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let expected = worker_session_name(&ws, team_a);
    assert_eq!(
        session_name, expected,
        "restart --team {team_a} should target session {expected}; got {session_name:?} (json={j})"
    );

    assert_eq!(ws.read_state()["teams"][team_b], other_team_before);

    // Cleanup
    let _ = run_ta(
        &ws,
        &[
            "stop",
            "--workspace",
            ws_path,
            "--team",
            team_a,
            "--json",
        ],
    );
    let _ = run_ta(
        &ws,
        &[
            "stop",
            "--workspace",
            ws_path,
            "--team",
            team_b,
            "--json",
        ],
    );
}
