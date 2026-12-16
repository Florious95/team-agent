//! P0-H3-1 RED (INC-1d), through the shipped entry.
//!
//! Contract (L2 `the-start-receipt-states-what-was-spawned-and-whether-the-
//! leader-is-bound`): the canonical receipt wraps every step as
//! `{action, agent, ok, phase, mode, receipt}`; a creation step's `mode` names
//! the session mode it applied (`fresh` for newly spawned teammates), never
//! `unknown`.
//!
//! Only the canonical receipt is observed, so the witness does not depend on
//! how the mode reaches it. A real fake-provider team is created by
//! `team-agent start --json` with an exact-owned fixture caller pane on a
//! private tmux server (no caller pane of the test runner is needed); the
//! fixture's private tmux root and its servers are reaped by the hermetic guard.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
use hermetic_guard::HermeticTestEnv;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

const TEAM_NAME: &str = "inc1dteam";

struct FreshTeam {
    env: HermeticTestEnv,
    workspace: PathBuf,
}

fn write_team_docs(workspace: &Path) {
    fs::create_dir_all(workspace.join("agents")).unwrap();
    fs::write(
        workspace.join("TEAM.md"),
        format!(
            "---\nname: {TEAM_NAME}\nobjective: creation mode contract.\nprovider: fake\n---\n"
        ),
    )
    .unwrap();
    fs::write(
        workspace.join("agents/worker.md"),
        "---\nname: worker\nrole: worker\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nworker.\n",
    )
    .unwrap();
}

fn named_team(tag: &str) -> FreshTeam {
    let env = HermeticTestEnv::for_subprocess_with_leader(tag);
    let workspace = env.workspace("project");
    let roster = workspace.join("roster");
    write_team_docs(&roster);
    let team = FreshTeam { env, workspace };
    let start = team.env.run_cli(
        &team.workspace,
        &[
            "start",
            "--from",
            roster.to_str().unwrap(),
            "--workspace",
            team.workspace.to_str().unwrap(),
            "--team",
            "named",
            "--json",
        ],
    );
    assert!(
        start.status.success(),
        "setup did not bind team: {}",
        String::from_utf8_lossy(&start.stdout)
    );
    team
}

#[test]
fn roster_directory_selects_the_same_team_for_status_and_restart_preview() {
    let team = named_team("roster-restart-preview");
    let roster = team.workspace.join("roster");
    let status = team.env.run_cli(&roster, &["status", "--json"]);
    assert!(status.status.success());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["team_key"], "named");
    let preview = team
        .env
        .run_cli(&roster, &["team", "restart", "--dry-run", "--json"]);
    let body: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert!(
        preview.status.success(),
        "same roster refused restart preview: {body}"
    );
    assert_eq!(body["scope"]["team"], status["team_key"], "{body}");
}

#[test]
fn removal_refusal_offers_canonical_command_for_the_selected_seat() {
    let team = named_team("remove-hint");
    let ws = team.workspace.to_str().unwrap();
    let out = team.env.run_cli(
        &team.workspace,
        &[
            "agent",
            "remove",
            "worker",
            "--workspace",
            ws,
            "--team",
            "named",
            "--json",
        ],
    );
    assert!(!out.status.success());
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    let hint = body["action"].as_str().unwrap();
    for part in [
        "team-agent agent remove",
        "worker",
        ws,
        "named",
        "--from-spec",
        "--confirm",
        "--force",
    ] {
        assert!(
            hint.contains(part),
            "missing {part:?} in recovery action: {hint}"
        );
    }
    // A destructive suggestion is inspected, not executed.
    let status = team.env.run_cli(
        &team.workspace,
        &[
            "status",
            "worker",
            "--workspace",
            ws,
            "--team",
            "named",
            "--json",
        ],
    );
    assert!(status.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["nodes"][0]["name"],
        "worker"
    );
}

#[test]
fn missing_named_profile_before_launch_reports_no_session_mode() {
    let env = HermeticTestEnv::for_subprocess_with_leader("missing-profile-mode");
    let ws = env.workspace("project");
    let roster = ws.join("roster");
    write_team_docs(&roster);
    fs::write(roster.join("agents/worker.md"),
        "---\nprovider: claude\nmodel: sonnet\nprofile: absent-profile\n---\nWorker.\n").unwrap();
    let out = env.run_cli(&ws, &["start", "--from", roster.to_str().unwrap(),
        "--team", "named", "--workspace", ws.to_str().unwrap(), "--json"]);
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{body}");
    let step = &body["steps"][0];
    assert_eq!(step["action"], "quick_start", "{body}");
    assert!(
        step["error"]
            .as_str()
            .unwrap()
            .contains("profile absent-profile not found"),
        "{body}"
    );
    assert!(!ws.join(".team/runtime/state.json").exists());
    assert_eq!(step["mode"], "not_applicable", "{step}");
}

#[test]
fn whole_team_stop_reports_no_session_mode_applies() {
    let team = named_team("team-stop-mode");
    let stop = team.env.run_cli(
        &team.workspace,
        &[
            "stop",
            "--workspace",
            team.workspace.to_str().unwrap(),
            "--team",
            "named",
            "--json",
        ],
    );
    let body: Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert!(
        stop.status.success(),
        "failed to stop the active team: {body}"
    );
    let steps = body["steps"].as_array().unwrap();
    assert!(!steps.is_empty());
    for step in steps {
        assert_eq!(
            step["mode"], "not_applicable",
            "stop did not apply a session mode: {step}"
        );
    }
}

#[test]
fn inc1d_canonical_start_creation_step_mode_is_fresh_never_unknown() {
    let env = HermeticTestEnv::for_subprocess_with_leader("inc1d-creation-mode");
    let workspace = env.workspace("inc1d");
    write_team_docs(&workspace);
    let ws = workspace.to_str().unwrap().to_string();
    let output = env.run_cli(&workspace, &["start", "--workspace", &ws, "--json"]);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "start --json must emit JSON; stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let creation = value["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["action"] == "quick_start")
        .unwrap_or_else(|| panic!("missing creation step: {value}"));
    assert!(
        value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect["action"] == creation["action"]
                && effect["effects"]["worker_panes_started"]
                    .as_array()
                    .is_some_and(|started| !started.is_empty())),
        "{value}"
    );
    assert_eq!(
        creation["ok"], true,
        "setup: the creation step must succeed; step={creation}"
    );
    assert_eq!(
        creation["mode"], "fresh",
        "INC-1d: the canonical receipt's creation step names the session mode it applied \
         (`fresh` for newly spawned teammates), never `unknown`; step action={} mode={}",
        creation["action"], creation["mode"]
    );
}
