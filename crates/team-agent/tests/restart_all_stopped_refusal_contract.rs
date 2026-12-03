//! P0-H4-1 (row R5, card H4#1): a whole-team restart with no restartable seat.
//!
//! Contract (L2 `backend:continuity/a-team-restart-rebuilds-its-roster-from-the-role-documents-and-leaves-stopped-seats-stopped`,
//! State / Branches): no seat of the team is restartable (every seat is stopped, paused or
//! retired, for example right after a whole-team stop) → the restart is refused before any
//! side effect: `ok: false`, exit 1, a `reason` saying that no seat is restartable, the stopped
//! seats listed, and a next action naming the command that reopens them (`team-agent start`
//! for the team, or `team-agent start <id>`). Nothing is spawned, killed or saved, and the
//! restart never answers `restarted` with an empty `agents` list.
//!
//! Black-box: the shipped binary, built-in fake workers, an owned private tmux server and an
//! owned fixture caller; no installed provider and no caller pane of the test runner.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::Value;

#[path = "e2e/framework.rs"]
mod framework;
use framework::*;

const TEAM: &str = "h4r5";

fn event_lines(ws: &TestWorkspace) -> Vec<Value> {
    std::fs::read_to_string(ws.events_jsonl_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn next_action_text(receipt: &Value) -> String {
    ["next_action", "next_actions", "action"]
        .iter()
        .filter_map(|key| receipt.get(*key))
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fixture step (same technique as the framework's crash-fixture teardown): the built-in fake
/// worker's pane cannot always prove its ownership to a whole-team stop, so every pane of the
/// exact team session is parked in place on a live `sleep 60` in the workspace (pane ids and
/// socket survive) before the shipped `stop` runs. The stop must then succeed.
fn park_team_panes_and_stop(ws: &TestWorkspace, team: &str) -> TaResult {
    let state = ws.read_state();
    let socket = state["teams"][team]["tmux_socket"]
        .as_str()
        .or_else(|| state["tmux_socket"].as_str())
        .filter(|socket| !socket.is_empty())
        .expect("state records the team's tmux socket")
        .to_string();
    let session = worker_session_name(ws, team);
    let workspace = ws.path().canonicalize().unwrap();
    let panes = std::process::Command::new("tmux")
        .args(["-S", &socket, "list-panes", "-s", "-t", &format!("={session}"), "-F", "#{pane_id}"])
        .output()
        .expect("list team panes");
    let pane_ids: Vec<String> = String::from_utf8_lossy(&panes.stdout).lines().map(str::to_owned).collect();
    assert!(panes.status.success() && !pane_ids.is_empty(), "fixture: list panes of {session}@{socket}");
    for pane in &pane_ids {
        let parked = std::process::Command::new("tmux")
            .args(["-S", &socket, "respawn-pane", "-k", "-c"])
            .arg(&workspace)
            .args(["-t", pane, "sleep", "60"])
            .output()
            .expect("park team pane");
        assert!(parked.status.success(), "fixture: park {pane} of {session}@{socket}");
    }
    let ws_str = ws.path().to_str().unwrap().to_string();
    run_ta(ws, &["stop", "--workspace", &ws_str, "--team", team, "--json"])
}

#[test]
fn restart_after_whole_team_stop_refuses_instead_of_reporting_an_empty_restart() {
    let ws = TestWorkspace::new("h4r5").with_fake_spec(&["alpha", "beta"]);
    let ws_str = ws.path().to_str().unwrap().to_string();
    let started = quick_start_fake(&ws, TEAM);
    assert!(
        quick_start_launched(&started),
        "fixture precondition: the fake team must start\nstdout={}\nstderr={}",
        started.stdout,
        started.stderr
    );
    let stopped = park_team_panes_and_stop(&ws, TEAM);
    assert!(
        stopped.json()["ok"] == true,
        "fixture precondition: the whole-team stop must succeed\nexit={} stdout={} stderr={}",
        stopped.exit_code,
        stopped.stdout,
        stopped.stderr
    );
    let before = ws.read_state();
    for id in ["alpha", "beta"] {
        let status = before["teams"][TEAM]["agents"][id]["status"]
            .as_str()
            .or_else(|| before["agents"][id]["status"].as_str())
            .unwrap_or("");
        assert!(
            status.eq_ignore_ascii_case("stopped"),
            "fixture precondition: {id} must be stopped after the whole-team stop; state={before}"
        );
    }
    let events_before = event_lines(&ws).len();

    let out = run_ta(&ws, &["restart", &ws_str, "--team", TEAM, "--json"]);
    let receipt = out.json();
    let new_events: Vec<Value> = event_lines(&ws).into_iter().skip(events_before).collect();
    let restart_spawns: Vec<&Value> = new_events
        .iter()
        .filter(|event| {
            event["source"] == "restart"
                && matches!(
                    event["event"].as_str(),
                    Some("provider.worker.spawn_argv" | "worker.spawn_timing" | "worker.launched")
                )
        })
        .collect();
    let agents_empty = receipt["agents"].as_array().is_some_and(|agents| agents.is_empty());
    let receipt_text = receipt.to_string();

    assert!(
        !(receipt["ok"] == true && receipt["status"] == "restarted" && agents_empty),
        "R5 contract (no restartable seat → refused before any side effect; never `restarted` with an empty \
         `agents` list) violated: the restart of a team whose seats are all stopped answered ok:true, \
         status:restarted, agents:[]\nexit={}\nreceipt={receipt_text}",
        out.exit_code
    );
    assert_eq!(
        (out.exit_code, receipt["ok"].clone()),
        (1, Value::Bool(false)),
        "R5 contract: a restart with no restartable seat is a refusal (ok:false, exit 1); receipt={receipt_text}"
    );
    assert!(
        receipt["reason"].as_str().is_some_and(|reason| !reason.trim().is_empty()),
        "R5 contract: the refusal carries a `reason` saying that no seat is restartable; receipt={receipt_text}"
    );
    assert!(
        receipt_text.contains("alpha") && receipt_text.contains("beta"),
        "R5 contract: the refusal lists the stopped seats (alpha, beta); receipt={receipt_text}"
    );
    assert!(
        next_action_text(&receipt).contains("team-agent start"),
        "R5 contract: the refusal's next action names the command that reopens the seats (`team-agent start`); \
         receipt={receipt_text}"
    );
    assert!(
        restart_spawns.is_empty(),
        "R5 contract: nothing is spawned by a refused restart; restart spawn events={restart_spawns:?}"
    );
    let after = ws.read_state();
    for id in ["alpha", "beta"] {
        assert_eq!(
            after["teams"][TEAM]["agents"][id]["status"], before["teams"][TEAM]["agents"][id]["status"],
            "R5 contract: a refused restart saves nothing; {id} changed\nbefore={before}\nafter={after}"
        );
    }
}
