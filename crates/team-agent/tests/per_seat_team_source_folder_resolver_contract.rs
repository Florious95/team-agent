//! P0-H4-6 (rows R13 and GR4, card H4#6, maintainer decision D4): one resolver for the
//! workspace input of every per-seat verb.
//!
//! Contracts:
//! - L2 `backend:continuity/a-teammate-is-stopped-alone-and-keeps-its-configuration-and-saved-session`,
//!   Trigger / Input: the workspace may be given as the workspace root, a path inside its
//!   `.team` folder, or the team's source folder (the folder its `TEAM.md` and `agents/` come
//!   from, recorded as the team's `team_dir`). All three resolve through the one team selector
//!   shared by every per-seat verb. A source folder recorded by exactly one team selects that
//!   team in its enclosing workspace; a source folder recorded by several teams is refused with
//!   the candidate teams and nothing is stopped.
//! - L2 `backend:state/a-team-selector-resolves-to-exactly-one-team-or-is-refused`: when several
//!   teams record the source folder, the input is refused with
//!   `team selector is ambiguous. <candidates>` over those teams; one resolver serves every
//!   per-seat verb (start, stop, reset, remove, restart of one seat).
//!
//! Black-box: the shipped binary, built-in fake workers, a source folder `roster/` inside the
//! workspace, an owned private tmux server and an owned fixture caller.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::PathBuf;

use serde_json::Value;

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::*;

fn write_roster(ws: &TestWorkspace) -> PathBuf {
    let roster = ws.path().join("roster");
    fs::create_dir_all(roster.join("agents")).unwrap();
    fs::write(
        roster.join("TEAM.md"),
        "---\nname: h4roster\nobjective: D4 resolver fixture.\nprovider: fake\ndisplay_backend: none\n---\n\nTeam.\n",
    )
    .unwrap();
    for id in ["alpha", "beta"] {
        fs::write(
            roster.join("agents").join(format!("{id}.md")),
            format!(
                "---\nname: {id}\nrole: Fake worker {id}\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nFake worker {id}.\n"
            ),
        )
        .unwrap();
    }
    roster
}

fn start_from(ws: &TestWorkspace, roster: &str, team: &str) {
    let ws_str = ws.path().to_str().unwrap();
    let started = run_ta(ws, &["start", "--from", roster, "--workspace", ws_str, "--team", team, "--no-display", "--json"]);
    assert!(
        quick_start_launched(&started),
        "fixture precondition: team {team} starts from {roster} for the workspace root\nstdout={}\nstderr={}",
        started.stdout,
        started.stderr
    );
}

fn seat(state: &Value, team: &str, id: &str) -> Value {
    state["teams"][team]["agents"][id].clone()
}

#[test]
fn per_seat_stop_and_start_given_the_team_source_folder_select_that_team() {
    let ws = TestWorkspace::new("h4d4one").with_owned_caller();
    let roster = write_roster(&ws);
    let roster_str = roster.to_str().unwrap().to_string();
    start_from(&ws, &roster_str, "h4d4");
    let before = ws.read_state();
    assert_eq!(
        before["teams"]["h4d4"]["team_dir"].as_str().map(|dir| fs::canonicalize(dir).unwrap()),
        Some(fs::canonicalize(&roster).unwrap()),
        "fixture precondition: the team records roster/ as its source folder; state={before}"
    );

    let stop = run_ta(&ws, &["stop", "beta", "--workspace", &roster_str, "--json"]);
    let stop_json = stop.json();
    let after_stop = ws.read_state();
    assert!(
        stop_json["ok"] == true && stop.exit_code == 0,
        "D4 contract (the team's source folder, recorded by exactly one team, selects that team for every per-seat \
         verb) violated: `stop beta --workspace <roster>` was refused\nexit={}\nstdout={}\nstderr={}",
        stop.exit_code,
        stop.stdout,
        stop.stderr
    );
    assert_eq!(
        (seat(&after_stop, "h4d4", "beta")["status"].clone(), seat(&after_stop, "h4d4", "alpha")["status"].clone()),
        (Value::String("stopped".into()), Value::String("running".into())),
        "D4 contract: only beta of the selected team is stopped and alpha keeps running; state={after_stop}"
    );

    let start = run_ta(&ws, &["start", "beta", "--workspace", &roster_str, "--json"]);
    let after_start = ws.read_state();
    assert!(
        start.json()["ok"] == true && seat(&after_start, "h4d4", "beta")["status"] == "running",
        "D4 contract: the same source-folder input selects the same team for `start beta`; one resolver serves \
         every per-seat verb\nexit={}\nstdout={}\nstderr={}\nstate={after_start}",
        start.exit_code,
        start.stdout,
        start.stderr
    );
}

#[test]
fn per_seat_stop_given_a_source_folder_shared_by_two_teams_is_refused_with_the_candidates() {
    let ws = TestWorkspace::new("h4d4two").with_owned_caller();
    let roster = write_roster(&ws);
    let roster_str = roster.to_str().unwrap().to_string();
    start_from(&ws, &roster_str, "h4d4a");
    start_from(&ws, &roster_str, "h4d4b");
    let before = ws.read_state();

    let stop = run_ta(&ws, &["stop", "beta", "--workspace", &roster_str, "--json"]);
    let text = format!("{}\n{}", stop.stdout, stop.stderr);
    let after = ws.read_state();

    assert!(
        text.contains("team selector is ambiguous") && text.contains("h4d4a") && text.contains("h4d4b"),
        "D4 contract (a source folder recorded by several teams is refused with `team selector is ambiguous. \
         <candidates>` naming those teams) violated\nexit={}\noutput={text}",
        stop.exit_code
    );
    assert_ne!(stop.exit_code, 0, "D4 contract: the ambiguous input is a refusal; output={text}");
    for team in ["h4d4a", "h4d4b"] {
        assert_eq!(
            seat(&after, team, "beta")["status"], seat(&before, team, "beta")["status"],
            "D4 contract: nothing is stopped on an ambiguous input; {team}/beta changed\nbefore={before}\nafter={after}"
        );
    }
}
