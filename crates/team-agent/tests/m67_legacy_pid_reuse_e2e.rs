//! A stopped, pre-birth-stamp worker retained a PID now used by a fresh Claude pane.
//! Start that pane via the real CLI. Only Claude is scripted: it waits for the
//! historical row to be seeded, then calls its generated stdio server as usual.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::{proc_guard::TmuxRoot, HermeticTestEnv};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

const CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, signal, subprocess, sys, time, tty
from pathlib import Path

if "--version" in sys.argv:
    print("2.1.354 (Claude Code)")
    sys.exit(0)
signal.alarm(90)
assert "--dangerously-skip-permissions" in sys.argv
config = Path(sys.argv[sys.argv.index("--mcp-config") + 1])
server = json.loads(config.read_text())["mcpServers"]["team_orchestrator"]
tty.setraw(0)
rule = "─" * 80
os.write(1, (f"\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[HClaude Code v2.1.354\r\n\r\n{rule}\r\n❯ \r\n{rule}").encode())
while not Path("ready").exists():
    time.sleep(0.02)

requests = [
    {"id":1, "method":"initialize", "params":{}},
    {"method":"notifications/initialized"},
    {"id":2, "method":"tools/list"},
    {"id":3, "method":"tools/call", "params":{"name":"send_message",
        "arguments":{"to":"leader", "content":"plan saved"}}},
]
wire = "".join(json.dumps(dict(jsonrpc="2.0", **r)) + "\n" for r in requests)
run = subprocess.run([server["command"], *server["args"]], input=wire, text=True,
                     capture_output=True, timeout=50)
Path("reply.tmp").write_text(json.dumps(dict(rc=run.returncode, out=run.stdout,
    err=run.stderr, pane=os.environ["TMUX_PANE"])))
os.replace("reply.tmp", "reply")
signal.pause()
"#;

#[derive(Debug)]
enum History {
    ReusedPid,
    UnrelatedPid,
    DifferentBirth,
    LiveDuplicate,
}

fn exercise(history: History) {
    let env = HermeticTestEnv::for_subprocess_with_leader("m67");
    let sockets = TmuxRoot::new();
    let ws = env.workspace("reuse");
    let claude = env.root().join("claude");
    fs::write(&claude, CLAUDE).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(env.root().to_owned()).chain(
        std::env::split_paths(&hermetic::path_with_test_binary(std::env::var_os("PATH"))),
    ))
    .unwrap();
    let out = env
        .worker_command(env!("CARGO_BIN_EXE_team-agent"), &ws)
        .env("HOME", env.home())
        .env("PATH", path)
        .env("TMUX_TMPDIR", sockets.path())
        .args([
            "start",
            "planner",
            "--team",
            "blue",
            "--provider",
            "claude",
            "--model",
            "claude-opus-5-6",
            "--bypass",
            "true",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "fixture: start: {out:?}");

    let state = ws.join(".team/runtime/state.json");
    let read = || -> Value { serde_json::from_slice(&fs::read(&state).unwrap()).unwrap() };
    let mut snapshot = read();
    let team = &snapshot["teams"]["blue"];
    let live = team["agents"]["planner"].clone();
    assert_eq!(live["status"], "running");
    assert!(live["pane_birth_identity"].is_string());
    let pid = live["pane_pid"].as_u64().unwrap();
    assert_ne!(pid, u64::from(std::process::id()));

    // Simulate PID recycling without relying on OS PID allocation. An old stop
    // kept pane_pid and spawned_at, but neither pane_id nor pane_birth_identity.
    let mut old = json!({
        "agent_id":"former", "owner_team_id":"archive", "provider":"claude",
        "status":"stopped", "explicit_stop":true, "pane_pid":pid,
        "spawned_at":(chrono::Utc::now() - chrono::Duration::days(60)).to_rfc3339()
    });
    match history {
        History::ReusedPid => {}
        History::UnrelatedPid => old["pane_pid"] = std::process::id().into(),
        History::DifferentBirth => {
            let birth =
                team_agent_contract::host::process::process_birth_identity(std::process::id())
                    .unwrap();
            assert_ne!(live["pane_birth_identity"], birth);
            old["pane_birth_identity"] = birth.into();
        }
        History::LiveDuplicate => {
            old = live.clone();
            old["agent_id"] = "former".into();
            old["owner_team_id"] = "archive".into();
        }
    }
    let archive = json!({
        "team_key":"archive", "workspace":ws, "status":"alive",
        "tmux_socket":team["tmux_socket"], "agents":{"former":old}
    });
    snapshot["teams"]
        .as_object_mut()
        .unwrap()
        .shift_insert(0, "archive".into(), archive);
    fs::write(&state, snapshot.to_string()).unwrap();
    fs::write(ws.join("ready"), "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    while !ws.join("reply").exists() {
        assert!(Instant::now() < deadline, "fixture: no MCP reply: {out:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let run: Value = serde_json::from_slice(&fs::read(ws.join("reply")).unwrap()).unwrap();
    assert_eq!(run["rc"], 0, "fixture: mcp-server: {run}");
    assert_eq!(run["pane"], live["pane_id"]);
    let frames: Vec<Value> = run["out"]
        .as_str()
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 3, "fixture: {run}");
    assert_eq!(
        frames[0]["result"]["serverInfo"]["name"],
        "team_orchestrator"
    );
    assert!(frames[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "send_message"));
    assert_eq!(frames[2]["id"], 3);
    let result = &frames[2]["result"];
    let text = result["content"][0]["text"].as_str().unwrap();
    let inbox = |team| {
        team_agent::inbox_store::read(&ws, "leader", 10, Some(team)).unwrap()["messages"].clone()
    };
    assert_eq!(read()["teams"]["archive"]["agents"]["former"], old);
    assert_eq!(inbox("archive"), json!([]));
    let messages = inbox("blue");
    if matches!(history, History::LiveDuplicate) {
        assert_eq!(result["isError"], true, "{text}");
        let error: Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["reason"], "mcp.scope_refused");
        assert_eq!(messages, json!([]));
        return;
    }
    assert_eq!(
        result["isError"], false,
        "{history:?}: send_message: {text}; inbox: {messages}"
    );
    assert_eq!(messages.as_array().unwrap().len(), 1, "{messages}");
    assert_eq!(messages[0]["sender"], "planner");
    assert_eq!(messages[0]["content"], "plan saved");
}

#[test]
fn a_stopped_legacy_worker_does_not_block_the_new_claude_reply() {
    exercise(History::ReusedPid);
}

#[test]
fn control_stopped_worker_with_an_unrelated_pid() {
    exercise(History::UnrelatedPid);
}

#[test]
fn control_stopped_worker_with_a_distinct_birth_stamp() {
    exercise(History::DifferentBirth);
}

#[test]
fn control_two_live_claims_still_refuse() {
    exercise(History::LiveDuplicate);
}
