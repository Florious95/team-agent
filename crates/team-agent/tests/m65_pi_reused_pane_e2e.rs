//! A workspace's tmux socket and pane number can be reused by a different team.
//! Only the historical leader row is seeded. The new seat is started by the CLI;
//! its Pi stand-in runs the generated stdio server and all three real MCP tools.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::{proc_guard::TmuxRoot, HermeticTestEnv};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");

const PI: &str = r#"#!/usr/bin/env node
process.title = 'pi';
if (process.argv.includes('--version')) { console.log('1.6.0'); process.exit(0); }
if (process.argv.includes('--list-models')) {
  console.log('provider  model  context\nfake  fake-model  1000'); process.exit(0);
}
setTimeout(() => process.exit(1), 90000);
if (!process.argv.includes('--old')) {
  const fs = require('node:fs');
  process.stdin.setRawMode(true);
  process.stdout.write('\x1b[?2004h');
  const config = JSON.parse(fs.readFileSync('.team/runtime/mcp/blue/worker.json'));
  const {command, args} = config.mcpServers.team_orchestrator;
  const rpc = (id, method, params) => JSON.stringify({jsonrpc:'2.0', id, method, params});
  const call = (id, name, args) => rpc(id, 'tools/call', {name, arguments:args});
  const input = [
    rpc(1, 'initialize', {}), rpc(undefined, 'notifications/initialized', {}), rpc(2, 'tools/list', {}),
    call(3, 'get_team_status', {}),
    call(4, 'send_message', {to:'leader', content:'reply-marker', mailbox:true}),
    call(5, 'report_result', {status:'success', summary:'result-marker',
      presentation:{sink:'casefile', class:'message', case_id:'case1'}}),
  ].join('\n') + '\n';
  const run = require('node:child_process').spawnSync(command, args, {input, encoding:'utf8', timeout:60000});
  fs.writeFileSync('reply.tmp', JSON.stringify({code:run.status, stdout:run.stdout, stderr:run.stderr,
    socket:process.env.TMUX.split(',')[0], pane:process.env.TMUX_PANE, pid:process.pid}));
  fs.renameSync('reply.tmp', 'reply');
}
"#;

#[derive(Debug)]
enum History {
    NoPid,
    PreviousPid,
    DifferentPane,
    Shutdown,
}

fn exercise(history: History) {
    let env = HermeticTestEnv::for_subprocess_with_leader("m65");
    let sockets = TmuxRoot::new();
    let ws = env.workspace("reuse");
    let pi = env.root().join("pi");
    fs::write(&pi, PI).unwrap();
    fs::set_permissions(&pi, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(env.root().to_owned()).chain(
        std::env::split_paths(&hermetic::path_with_test_binary(std::env::var_os("PATH"))),
    ))
    .unwrap();

    // Capture the original pane on the workspace socket, then retire that server.
    let name = format!(
        "ta-{}",
        team_agent::tmux_backend::workspace_short_hash_pub(&ws)
    );
    let tmux = |args: &[&str]| {
        let out = Command::new(hermetic::fixture_tmux_binary())
            .env_clear()
            .env("HOME", env.home())
            .env("PATH", &path)
            .env("TMUX_TMPDIR", sockets.path())
            .env("SHELL", "/bin/sh")
            .current_dir(&ws)
            .args(["-f", "/dev/null", "-L", &name])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let old = tmux(&[
        "new-session",
        "-d",
        "-s",
        "old",
        "-P",
        "-F",
        "#{socket_path} #{pane_id} #{pane_pid}",
        "exec pi --old",
    ]);
    let mut fields = old.split_whitespace();
    let socket = fields.next().unwrap();
    let pane = fields.next().unwrap();
    let pid: u32 = fields.next().unwrap().parse().unwrap();
    let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
    tmux(&["kill-server"]);

    // Two old formats: no carrier at all, or a carrier lifetime but no Pi occupant.
    let mut receiver = json!({
        "status":"attached", "mode":"direct_tmux", "provider":"pi", "session_name":"old",
        "tmux_socket":socket, "pane_id":pane, "leader_session_uuid":"old-session", "owner_epoch":1
    });
    if matches!(history, History::PreviousPid) {
        receiver["pane_pid"] = pid.into();
        receiver["pane_birth_identity"] = birth.into();
    }
    if matches!(history, History::DifferentPane) {
        receiver["pane_id"] = "%99".into();
    }
    let mut old_team =
        json!({"team_key":"current", "workspace":ws, "agents":{}, "leader_receiver":receiver});
    if matches!(history, History::Shutdown) {
        old_team["status"] = "shutdown".into();
    }
    let state = ws.join(".team/runtime/state.json");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    fs::write(
        &state,
        json!({"active_team_key":"current", "teams":{"current":old_team}}).to_string(),
    )
    .unwrap();

    let out = env
        .worker_command(BIN, &ws)
        .env("HOME", env.home())
        .env("PATH", path)
        .env("TMUX_TMPDIR", sockets.path())
        .args([
            "start",
            "worker",
            "--team",
            "blue",
            "--provider",
            "pi",
            "--model",
            "fake/fake-model",
            "--bypass",
            "false",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "fixture: start: {out:?}");
    let deadline = Instant::now() + Duration::from_secs(75);
    while !ws.join("reply").exists() {
        assert!(
            Instant::now() < deadline,
            "fixture: no MCP response after start: {out:?}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    let run: Value = serde_json::from_slice(&fs::read(ws.join("reply")).unwrap()).unwrap();
    assert_eq!(run["code"], 0, "fixture: mcp-server: {run}");
    assert_eq!(run["pane"], pane);
    assert_eq!(run["socket"], socket);
    let snapshot: Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
    assert_eq!(
        snapshot["teams"]["current"]["leader_receiver"], receiver,
        "the previous leader must not be rebound to the worker"
    );
    let worker = &snapshot["teams"]["blue"]["agents"]["worker"];
    assert_eq!(worker["status"], "running");
    assert_ne!(worker["pane_pid"].as_u64().unwrap(), u64::from(pid));
    assert_eq!(worker["pane_id"], pane);

    let frames: Vec<Value> = run["stdout"]
        .as_str()
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 5, "fixture: {run}");
    assert_eq!(
        frames[0]["result"]["serverInfo"]["name"],
        "team_orchestrator"
    );
    let tools = frames[1]["result"]["tools"].as_array().unwrap();
    for name in ["get_team_status", "send_message", "report_result"] {
        assert!(
            tools.iter().any(|tool| tool["name"] == name),
            "fixture: {name} not advertised"
        );
    }
    let failures: Vec<_> = frames[2..]
        .iter()
        .filter(|frame| frame["result"]["isError"] != false)
        .map(|frame| frame["result"]["content"][0]["text"].as_str().unwrap())
        .collect();
    assert!(
        failures.is_empty(),
        "{history:?}: a former leader blocked worker MCP:\n{}",
        failures.join("\n")
    );
    let status: Value =
        serde_json::from_str(frames[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["team_key"], "blue");
    assert_eq!(worker["pi_occupant"]["pid"], run["pid"]);
    let inbox = |team| {
        team_agent::inbox_store::read(&ws, "leader", 10, Some(team)).unwrap()["messages"].clone()
    };
    assert_eq!(inbox("current"), json!([]));
    let stored = inbox("blue");
    let messages = stored.as_array().unwrap();
    assert_eq!(messages.len(), 2, "{stored}");
    for marker in ["reply-marker", "result-marker"] {
        assert!(
            messages
                .iter()
                .any(|m| m["sender"] == "worker" && m.to_string().contains(marker)),
            "{stored}"
        );
    }
}

#[test]
fn older_pi_leader_without_pid_does_not_block_a_new_worker() {
    exercise(History::NoPid);
}

#[test]
fn retired_pi_leader_generation_does_not_block_a_new_worker() {
    exercise(History::PreviousPid);
}

#[test]
fn control_other_pane() {
    exercise(History::DifferentPane);
}

#[test]
fn control_shutdown_team() {
    exercise(History::Shutdown);
}
