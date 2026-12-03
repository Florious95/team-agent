//! P0-H2-7b (row T2, maintainer ruling T2 option A, 2026-12-03).
//!
//! Contract: L2 backend:terminal/the-orphan-gate-reports-and-removes-only-orphans-of-its-own-workspace
//! — in every workspace, a provider or MCP process whose command names this
//! workspace and that no live team record of this workspace owns is reported with
//! reason `unowned` and `action: "report"`; such a row makes the dry run answer
//! `ok: false`, `status: "failed"`, `action_required: true` (exit 1), and
//! `--fix --confirm` never signals it: it goes to `failed` with
//! `action: "skipped"` and `reason: "unowned"`.
//!
//! Hermetic: an ordinary (unmarked) workspace with no team state; two long-lived
//! test-owned `/bin/sleep` children whose argv names the workspace (the shapes of
//! a team MCP server and of a Claude worker's --mcp-config) stand in for escaped
//! team processes. Every CLI child starts from a cleared environment with its own
//! HOME, TMPDIR and cwd; no tmux server or caller pane is involved.
#![cfg(unix)]

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

use serde_json::Value;

struct Escaped(Child);

impl Drop for Escaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn case_root(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "ta-h2-7b-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn spawn_escaped(argv0: String, ws: &Path, home: &Path) -> Escaped {
    let child = Command::new("/bin/sleep")
        .arg0(argv0)
        .arg("120")
        .env_clear()
        .env("HOME", home)
        .current_dir(ws)
        .spawn()
        .expect("spawn escaped stand-in");
    Escaped(child)
}

fn doctor(ws: &Path, home: &Path, tmp: &Path, extra: &[&str]) -> (Output, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args(["doctor", "--workspace"])
        .arg(ws)
        .args(["--gate", "orphans"])
        .args(extra)
        .arg("--json")
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", tmp)
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()))
        .current_dir(ws)
        .output()
        .expect("run team-agent doctor");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let body = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!("doctor must answer JSON: {error}; stdout={stdout} stderr={}", String::from_utf8_lossy(&output.stderr))
    });
    (output, body)
}

fn row_for<'a>(rows: &'a Value, pid: u32) -> Option<&'a Value> {
    rows.as_array()?.iter().find(|row| row["pid"] == serde_json::json!(pid))
}

#[test]
fn orphan_gate_reports_escaped_team_processes_of_an_ordinary_workspace_as_unowned_and_never_signals_them() {
    let root = case_root("unowned");
    let ws = root.join("project");
    let home = root.join("home");
    let tmp = root.join("tmp");
    for dir in [&ws, &home, &tmp] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let ws_text = ws.display().to_string();
    let mcp = spawn_escaped(format!("team-agent mcp-server --workspace {ws_text}"), &ws, &home);
    let provider = spawn_escaped(
        format!(
            "claude --mcp-config {{\"mcpServers\":{{\"team_orchestrator\":{{\"command\":\"team-agent\",\"args\":[\"mcp-server\",\"--workspace\",\"{ws_text}\"],\"env\":{{\"TEAM_AGENT_WORKSPACE\":\"{ws_text}\"}}}}}}}} --model claude-haiku-5-5"
        ),
        &ws,
        &home,
    );
    let (mcp_pid, provider_pid) = (mcp.0.id(), provider.0.id());

    let (dry, body) = doctor(&ws, &home, &tmp, &[]);
    let mut violated = Vec::new();
    if dry.status.code() != Some(1) {
        violated.push(format!("dry run exit code must be 1, got {:?}", dry.status.code()));
    }
    if body["ok"] != Value::Bool(false) || body["status"] != "failed" || body["action_required"] != Value::Bool(true) {
        violated.push(format!(
            "dry run must answer ok=false, status=failed, action_required=true; got ok={} status={} action_required={}",
            body["ok"], body["status"], body["action_required"]
        ));
    }
    for (pid, kind) in [(mcp_pid, "mcp_process"), (provider_pid, "provider_process")] {
        match row_for(&body["orphans"], pid) {
            Some(row) if row["reason"] == "unowned" && row["action"] == "report" && row["kind"] == kind => {}
            other => violated.push(format!(
                "pid {pid} must be an orphans row with kind {kind}, reason \"unowned\", action \"report\"; got {other:?}"
            )),
        }
    }
    assert!(
        violated.is_empty(),
        "T2: in an ordinary workspace the orphan gate must report escaped team processes that no \
         live team record owns as `unowned` rows (report-only). Violated: {violated:#?}\nbody={body}"
    );

    let (_fixed, fix_body) = doctor(&ws, &home, &tmp, &["--fix", "--confirm"]);
    let mut violated = Vec::new();
    for (pid, child) in [(mcp_pid, &mcp), (provider_pid, &provider)] {
        let alive = Command::new("/bin/kill").args(["-0", &pid.to_string()]).status().is_ok_and(|s| s.success());
        if !alive {
            violated.push(format!("pid {pid} must still be alive after --fix --confirm (child {:?})", child.0.id()));
        }
        if row_for(&fix_body["killed"], pid).is_some() {
            violated.push(format!("pid {pid} must not be listed under killed"));
        }
        match row_for(&fix_body["failed"], pid) {
            Some(row) if row["action"] == "skipped" && row["reason"] == "unowned" => {}
            other => violated.push(format!(
                "pid {pid} must be listed under failed with action \"skipped\" and reason \"unowned\"; got {other:?}"
            )),
        }
    }
    assert!(
        violated.is_empty(),
        "T2: `--fix --confirm` must never signal an `unowned` row. Violated: {violated:#?}\nbody={fix_body}"
    );
    drop((mcp, provider));
    let _ = std::fs::remove_dir_all(&root);
}
