//! P0-H2-5 (row GR25 / R8(2), maintainer decision D6-R8, 2026-12-03).
//!
//! Contract: L2 backend:continuity/a-team-shutdown-reports-a-truthful-bounded-outcome-and-records-the-stop-only-when-clean
//! (Trigger / Input): when the state file is missing but the workspace still holds
//! a team's runtime records (its runtime spec or its team runtime directory),
//! `stop` fails closed before any kill: `ok` false, `status` `failed`, empty
//! `killed_sessions`, an `error` that says the state is missing, that nothing was
//! reaped, and to run `team-agent doctor --gate orphans`, exit 1.
//!
//! Hermetic: the CLI child starts from a cleared environment with its own HOME,
//! TMPDIR and cwd; no tmux server or caller pane is involved (the refusal happens
//! before any transport is opened).
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn case_root(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "ta-h2-5-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn stop_with_missing_state_file_fails_closed_and_names_the_orphan_gate() {
    let root = case_root("missing-state");
    let ws = root.join("ws");
    let home = root.join("home");
    let tmp = root.join("tmp");
    for dir in [&ws, &home, &tmp] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // The team's runtime record survives (its runtime spec), but state.json is gone.
    let runtime_team = ws.join(".team/runtime/current");
    std::fs::create_dir_all(&runtime_team).unwrap();
    std::fs::write(runtime_team.join("team.spec.yaml"), "name: current\nagents: []\n").unwrap();
    assert!(!ws.join(".team/runtime/state.json").exists(), "fixture: state file must be missing");

    let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args(["stop", "--workspace"])
        .arg(&ws)
        .args(["--team", "current", "--json"])
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&ws)
        .output()
        .expect("run team-agent stop");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let body: Value = serde_json::from_str(stdout.trim())
        .or_else(|_| serde_json::from_str(stderr.trim()))
        .unwrap_or_else(|error| panic!("stop must answer JSON: {error}; stdout={stdout} stderr={stderr}"));
    let error = body["error"].as_str().unwrap_or_default().to_ascii_lowercase();

    let mut violated = Vec::new();
    if output.status.code() != Some(1) {
        violated.push(format!("exit code must be 1, got {:?}", output.status.code()));
    }
    if body["ok"] != Value::Bool(false) {
        violated.push("ok must be false".to_string());
    }
    if body["status"] != "failed" {
        violated.push(format!("status must be \"failed\", got {}", body["status"]));
    }
    if body["killed_sessions"] != serde_json::json!([]) {
        violated.push(format!("killed_sessions must be an empty list, got {}", body["killed_sessions"]));
    }
    if !(error.contains("state") && error.contains("missing")) {
        violated.push("error must say the state is missing".to_string());
    }
    if !(error.contains("nothing") && error.contains("reap")) {
        violated.push("error must say that nothing was reaped".to_string());
    }
    if !error.contains("team-agent doctor --gate orphans") {
        violated.push("error must name `team-agent doctor --gate orphans` as the next step".to_string());
    }
    assert!(
        violated.is_empty(),
        "D6-R8 missing-state stop must fail closed (ok false, status failed, empty killed_sessions, \
         error naming the missing state, nothing reaped and `team-agent doctor --gate orphans`, exit 1). \
         Violated: {violated:#?}\nbody={body}\nstderr={stderr}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
