//! P0-H4-7 (row T10, card H4#7): a scoped save of one team never rewrites a sibling team.
//!
//! Contract (L2 `backend:state/a-team-scoped-save-rewrites-only-its-own-team-entry`, Boundary
//! Rules): whatever authority the write carries, a scoped save of one team never rewrites
//! another team's entry: every sibling row, its seats as well as its team-level fields such as
//! `status`, is taken from the lock-held file, so a sibling team stopped while this team's
//! operation ran stays stopped with no pane recorded after this team's save.
//!
//! Deterministic witness of the card's overlap (restart of team A while team B is stopped):
//! the test reads the workspace state the way team A's long operation does at its start,
//! stops team B through the shipped CLI, and then saves team A's projected view through the
//! public scoped-save call with that earlier copy. Team B's entry must still be the one its
//! stop wrote.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::Value;
use team_agent::state::persist::load_runtime_state;
use team_agent::state::projection::save_team_scoped_state;

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::*;

const TEAM_A: &str = "h4t10a";
const TEAM_B: &str = "h4t10b";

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
fn scoped_save_of_one_team_keeps_a_sibling_stopped_meanwhile() {
    let ws = TestWorkspace::new("h4t10").with_fake_spec(&["alpha", "beta"]);
    for team in [TEAM_A, TEAM_B] {
        let started = quick_start_fake(&ws, team);
        assert!(
            quick_start_launched(&started),
            "fixture precondition: team {team} starts\nstdout={}\nstderr={}",
            started.stdout,
            started.stderr
        );
    }
    // Team A's long operation reads the workspace document at its start.
    let earlier = load_runtime_state(ws.path()).expect("load state");
    assert_eq!(
        earlier["teams"][TEAM_B]["agents"]["alpha"]["status"], "running",
        "fixture precondition: team B is running when team A's operation reads the state; state={earlier}"
    );

    // Meanwhile team B is stopped through the shipped CLI.
    let stopped = park_team_panes_and_stop(&ws, TEAM_B);
    assert!(
        stopped.json()["ok"] == true,
        "fixture precondition: team B's stop succeeds\nexit={} stdout={} stderr={}",
        stopped.exit_code,
        stopped.stdout,
        stopped.stderr
    );
    let b_after_stop = load_runtime_state(ws.path()).unwrap()["teams"][TEAM_B].clone();
    for id in ["alpha", "beta"] {
        assert!(
            b_after_stop["agents"][id]["status"].as_str().is_some_and(|status| status.eq_ignore_ascii_case("stopped")),
            "fixture precondition: team B's stop recorded {id} stopped; team B={b_after_stop}"
        );
    }

    // Team A then saves its own projected view, built from the earlier read.
    let mut view_a = earlier["teams"][TEAM_A].clone();
    let object = view_a.as_object_mut().expect("team A entry is an object");
    object.insert("team_key".into(), Value::String(TEAM_A.into()));
    object.insert("teams".into(), earlier["teams"].clone());
    save_team_scoped_state(ws.path(), &view_a).expect("team A's scoped save succeeds");

    let after = load_runtime_state(ws.path()).unwrap();
    let b_after_save = after["teams"][TEAM_B].clone();
    assert_eq!(
        b_after_save, b_after_stop,
        "T10 contract (a scoped save of one team never rewrites another team's entry; a sibling stopped meanwhile \
         stays stopped with no pane recorded) violated: team A's scoped save rewrote team B's entry from the earlier copy\n\
         team B after its stop={b_after_stop}\nteam B after team A's save={b_after_save}"
    );
}
