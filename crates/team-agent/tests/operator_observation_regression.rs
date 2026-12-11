//! Real CLI receipts and the actions an operator can actually execute.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
use hermetic::HermeticTestEnv;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

#[test]
fn profile_inspection_command_survives_spaces_and_quotes_in_workspace() {
    let env = HermeticTestEnv::for_subprocess_with_leader("profile-inspect");
    let ws = env.workspace("team's space");
    let init = env.run_cli(
        &ws,
        &[
            "profile",
            "init",
            "demo",
            "--workspace",
            ws.to_str().unwrap(),
            "--team",
            "alpha",
            "--json",
        ],
    );
    assert!(init.status.success());
    let body: Value = serde_json::from_slice(&init.stdout).unwrap();
    let command = body["safe_inspection_command"].as_str().unwrap();
    let bin = Path::new(env!("CARGO_BIN_EXE_team-agent"));
    let mut shell = Command::new("/bin/sh");
    env.configure_command(&mut shell);
    let out = shell
        .env("PATH", bin.parent().unwrap())
        .current_dir(env.root())
        .args(["-c", command])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "could not run inspection command verbatim: {command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn unreadable_worker_approval_window_is_not_a_verified_zero() {
    let env = HermeticTestEnv::for_subprocess_with_leader("approval-coverage");
    let ws = env.workspace("scope");
    let state = ws.join(".team/runtime/state.json");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    let team = json!({"team_key":"alpha", "status":"running", "session_name":"alpha",
        "tmux_socket":env.root().join("absent.sock"), "workspace":ws, "agents":{"work":{"provider":"pi","status":"running","pane_id":"%1"}}});
    let mut root = team.clone();
    root["active_team_key"] = json!("alpha");
    root["teams"] = json!({"alpha":team});
    fs::write(&state, root.to_string()).unwrap();
    let out = env.run_cli(
        &ws,
        &[
            "approvals",
            "work",
            "--team",
            "alpha",
            "--workspace",
            ws.to_str().unwrap(),
            "--json",
        ],
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !(out.status.success() && body["ok"] == true && body["waiting"] == false),
        "could not read the only worker, yet reported no pending approvals: {body}"
    );
}

#[test]
fn schedule_cancel_distinguishes_an_absent_job_from_bad_syntax() {
    let env = HermeticTestEnv::for_subprocess_with_leader("cancel-refusal");
    let ws = env.workspace("empty");
    let cancel = |id| env.run_cli(&ws, &["schedule", "cancel", id, "--json"]);
    assert_eq!(cancel("invalid").status.code(), Some(2));
    let absent = cancel("sched_123abc");
    assert_eq!(
        absent.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&absent.stdout)
    );
    let body: Value = serde_json::from_slice(&absent.stdout).unwrap();
    assert!(body["error"].as_str().unwrap().contains("sched_123abc"));
}

#[test]
fn lifecycle_help_distinguishes_reset_from_preserving_an_existing_seat() {
    let env = HermeticTestEnv::for_subprocess_with_leader("reset-guidance");
    let ws = env.workspace("empty");
    assert!(
        env.run_cli(&ws, &["agent", "reset", "--help"])
            .status
            .success()
    );
    for args in [
        vec!["--help"],
        vec!["stop", "--help"],
        vec!["restart", "--help"],
    ] {
        let help = env.run_cli(&ws, &args);
        assert!(help.status.success());
        let text = String::from_utf8(help.stdout).unwrap();
        assert!(
            text.contains("agent reset"),
            "no explicit reset path in {args:?}"
        );
    }
}

#[test]
fn machine_usage_does_not_point_to_its_own_failing_help() {
    let env = HermeticTestEnv::for_subprocess_with_leader("machine-help-next");
    let ws = env.workspace("empty");
    let out = env.run_cli(&ws, &["wait"]);
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8(out.stderr).unwrap();
    assert!(
        !text.contains("team-agent wait --help"),
        "unusable advice: {text}"
    );
    assert!(
        text.contains("team-agent --help"),
        "no runnable next step: {text}"
    );
    assert!(env.run_cli(&ws, &["--help"]).status.success());
}
