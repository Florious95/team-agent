//! Issue #580 RED at the CLI: two teams in one workspace whose tmux session
//! names share a prefix (`crew` → `team-<h>-crew`, `crew2` → `team-<h>-crew2`).
//! Starting or stopping one team never acts on, refuses because of, or
//! reports the other. Only owned workspace and tmux resources are inspected.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#![cfg(unix)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;

use hermetic_guard::HermeticTestEnv;
use serde_json::{json, Value};
use serial_test::serial;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Teams {
    env: HermeticTestEnv,
    workspace: PathBuf,
}

/// Kills the workspace tmux server even when an assertion fails.
struct ServerGuard(Option<PathBuf>);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(socket) = &self.0 {
            let _ = Command::new("tmux").arg("-S").arg(socket).arg("kill-server").output();
        }
    }
}

impl Teams {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::for_subprocess_with_leader(tag);
        let workspace = env.workspace("ws");
        for (team, seat) in [("crew", "c1"), ("crew2", "d1")] {
            let dir = workspace.join(".team").join(team);
            std::fs::create_dir_all(dir.join("agents")).expect("create team dir");
            std::fs::write(
                dir.join("TEAM.md"),
                format!("---\nname: {team}\nobjective: prefix sibling isolation\nprovider: fake\n---\n\nTeam.\n"),
            )
            .expect("write TEAM.md");
            std::fs::write(
                dir.join("agents").join(format!("{seat}.md")),
                format!(
                    "---\nname: {seat}\nrole: fake worker\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nFake worker.\n"
                ),
            )
            .expect("write role");
        }
        Self { env, workspace }
    }

    fn cli(&self, args: &[&str]) -> (Output, Value) {
        let output = self.env.run_cli(&self.workspace, args);
        let body = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{args:?} must print JSON ({error}); stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, body)
    }

    fn start(&self, team: &str) -> (Output, Value) {
        let from = path_string(&self.workspace.join(".team").join(team));
        let ws = path_string(&self.workspace);
        self.cli(&["start", "--from", &from, "--workspace", &ws, "--team", team, "--json"])
    }

    fn stop(&self, team: &str) -> (Output, Value) {
        let ws = path_string(&self.workspace);
        self.cli(&["stop", "--workspace", &ws, "--team", team, "--json"])
    }

    fn state(&self) -> Value {
        let path = self.workspace.join(".team/runtime/state.json");
        serde_json::from_slice(&std::fs::read(path).expect("read state")).expect("parse state")
    }

    fn socket(&self) -> PathBuf {
        PathBuf::from(self.state()["tmux_socket"].as_str().expect("state tmux_socket"))
    }

    fn session_of(&self, team: &str) -> String {
        let state = self.state();
        state["teams"][team]["session_name"]
            .as_str()
            .unwrap_or_else(|| panic!("teams.{team}.session_name missing: {state}"))
            .to_string()
    }
}

fn tmux_lines(socket: &Path, args: &[&str]) -> Option<Vec<String>> {
    let output = Command::new("tmux").arg("-S").arg(socket).args(args).output().ok()?;
    output.status.success().then(|| {
        let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout).lines().map(str::to_string).collect();
        lines.sort();
        lines
    })
}

fn has_exact_session(socket: &Path, session: &str) -> bool {
    tmux_lines(socket, &["list-sessions", "-F", "#{session_name}"])
        .is_some_and(|sessions| sessions.iter().any(|name| name == session))
}

fn panes_of(socket: &Path, session: &str) -> Vec<String> {
    tmux_lines(socket, &["list-panes", "-s", "-t", &format!("={session}:"), "-F", "#{window_name} #{pane_id}"])
        .unwrap_or_default()
}

fn shutdown_receipt(body: &Value) -> &Value {
    &body["steps"][0]["receipt"]
}

fn path_string(path: &Path) -> String {
    path.to_str().expect("UTF8 path").to_string()
}

#[test]
#[serial]
fn r_stopping_a_team_beside_a_running_team_whose_session_name_extends_it_answers_ok_and_spares_it() {
    let teams = Teams::new("u10-stop");
    let (_, body) = teams.start("crew");
    assert_eq!(body["ok"], json!(true), "fixture start crew: {body}");
    let _guard = ServerGuard(Some(teams.socket()));
    let (_, body) = teams.start("crew2");
    assert_eq!(body["ok"], json!(true), "fixture start crew2: {body}");
    let socket = teams.socket();
    let crew = teams.session_of("crew");
    let crew2 = teams.session_of("crew2");
    assert!(crew2.starts_with(&crew) && crew2 != crew, "fixture: {crew2} extends {crew}");
    let crew2_panes = panes_of(&socket, &crew2);
    assert!(!crew2_panes.is_empty(), "fixture: crew2 runs");

    let (output, body) = teams.stop("crew");
    let receipt = shutdown_receipt(&body);
    assert_eq!(
        (output.status.code(), body["ok"].clone()),
        (Some(0), json!(true)),
        "stop --team crew beside a running crew2 answers ok with exit 0: {body}"
    );
    assert_eq!(receipt["residuals"]["sessions"], json!([]), "no residual session: {body}");
    for field in [&receipt["killed_sessions"], &receipt["spared_sessions"], &receipt["residuals"]["sessions"]] {
        assert!(!field.to_string().contains(&format!("\"{crew2}\"")), "the stop never names {crew2}: {body}");
    }
    assert!(!has_exact_session(&socket, &crew), "crew's session is gone");
    assert_eq!(panes_of(&socket, &crew2), crew2_panes, "every crew2 pane stays alive");

    let (output, body) = teams.stop("crew2");
    assert_eq!((output.status.code(), body["ok"].clone()), (Some(0), json!(true)), "stop crew2: {body}");
    assert!(!has_exact_session(&socket, &crew2), "crew2's session is gone after its own stop");
}

#[test]
#[serial]
fn r_starting_a_new_team_beside_a_running_team_whose_session_name_extends_it_opens_its_own_session() {
    let teams = Teams::new("u10-start");
    let (_, body) = teams.start("crew2");
    assert_eq!(body["ok"], json!(true), "fixture start crew2: {body}");
    let _guard = ServerGuard(Some(teams.socket()));
    let socket = teams.socket();
    let crew2 = teams.session_of("crew2");
    let crew2_panes = panes_of(&socket, &crew2);
    assert!(!crew2_panes.is_empty(), "fixture: crew2 runs");

    let (output, body) = teams.start("crew");
    assert_eq!(
        (output.status.code(), body["ok"].clone()),
        (Some(0), json!(true)),
        "start --team crew beside a running crew2 is not refused as an existing session: {body}"
    );
    let crew = teams.session_of("crew");
    assert!(crew2.starts_with(&crew) && crew2 != crew, "fixture: {crew2} extends {crew}");
    assert!(has_exact_session(&socket, &crew), "crew runs in its own session");
    assert!(
        panes_of(&socket, &crew).iter().any(|pane| pane.starts_with("c1 ")),
        "crew's seat window is in crew's session: {:?}",
        panes_of(&socket, &crew)
    );
    assert_eq!(panes_of(&socket, &crew2), crew2_panes, "crew2 receives no window and loses none");
}
