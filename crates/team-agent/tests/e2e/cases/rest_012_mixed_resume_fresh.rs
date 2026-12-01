//! E2E-REST-012: restart auto-freshes two never-captured fake workers.
//!
//! Both workers have a null session ID and no first send. The 0.4.7
//! partial-resume policy must rebuild both without --allow-fresh because
//! neither has context to lose. This is not a mixed resume/fresh fixture.

use crate::framework::*;

#[test]
fn rest_012_restart_mixed_never_captured_auto_fresh_partial_resume() {
    let team_id = "rest012";
    let ws = TestWorkspace::new(team_id).with_fake_spec(&["a", "b"]);
    let qs = quick_start_fake(&ws, team_id);
    assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);

    let ws_path = ws.path().to_str().unwrap();
    park_team_panes_and_shutdown(
        &ws,
        team_id,
        &["shutdown", "--workspace", ws_path, "--keep-logs", "--json"],
    );

    ws.seed_crashed_workers_for_restart(team_id, &["a", "b"]);
    let out = run_ta(&ws, &["restart", ws_path, "--json"]);
    let j = out.json();
    assert!(
        !out.stderr.contains("panicked"),
        "restart stderr contains panic: {}",
        out.stderr
    );

    assert!(
        restart_rebuild_completed(&j),
        "0.4.7 partial-resume: multi-worker never-captured team must auto-fresh; got {j}"
    );

    let dump = serde_json::to_string(&j).unwrap();
    assert!(
        dump.contains("\"a\"") && dump.contains("\"b\""),
        "restart JSON should mention both worker ids; got {dump}"
    );
}
