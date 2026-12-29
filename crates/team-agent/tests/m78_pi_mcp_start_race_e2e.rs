//! M78: a new Pi worker whose first message arrives while its MCP server starts must keep its team tools.
//!
//! The server reads the state, inspects the terminal, and then has to find the Pi that this first send
//! has just recorded. On 5652d4f4 it keeps the older copy, refuses its own seat and never looks again.
//!
//! r6-hermetic-static-guard: real-machine isolation. Every command runs inside HermeticTestEnv with a private
//! HOME, a private TMUX server directory and no inherited TEAM_AGENT_WORKSPACE or caller identity.
//! Only Pi is scripted, and no model is called. The CLI, the generated server and tmux are real. A tmux
//! wrapper on PATH holds or fails exactly one call: the first look at the terminal by the starting server.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::{proc_guard::TmuxRoot, HermeticTestEnv};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TOOLS: [&str; 3] = ["get_team_status", "send_message", "report_result"];

/// As Pi's own extension does: publish the editor first, then connect the server and keep it.
/// Once it has answered, a second server beneath the same Pi shows what the state on disk allows.
const PI: &str = r#"#!/usr/bin/env node
process.title = 'pi';
const args = process.argv.slice(2);
if (args.includes('--version')) { console.log('1.8.0'); process.exit(0); }
if (args.includes('--list-models')) { console.log('provider model\nfake fake-model'); process.exit(0); }
setTimeout(() => process.exit(1), 150000);
const fs = require('node:fs'), path = require('node:path'), { spawn } = require('node:child_process');
const extension = args[args.indexOf('-e') + 1];
const config = JSON.parse(fs.readFileSync(extension, 'utf8').split('\n')[0].split(' = ')[1].replace(/;$/, ''));
const publish = (name, text) => { fs.writeFileSync(name + '.tmp', text); fs.renameSync(name + '.tmp', name); };
const border = '─'.repeat(60);
process.stdin.setRawMode(true);
let typed = '';
process.stdin.on('data', data => {
  typed += data;
  if (typed.startsWith('\x1b[200~') && typed.endsWith('\x1b[201~\r')) publish('submitted', typed.slice(6, -7));
});
process.stdout.write('\x1b[?2004h\r\n' + border + '\r\n\r\n' + border + '\r\n ~/fixture  0%/200k  fake-model');
publish(path.join(path.dirname(extension), 'editor-submit-ready'), config.editorSubmitGeneration);

const rpc = (id, method, params) => JSON.stringify({jsonrpc:'2.0', id, method, params}) + '\n';
const call = (id, name, args) => rpc(id, 'tools/call', {name, arguments:args});
const serve = (frames, count, done) => {
  const server = spawn(config.command, config.args, {stdio:['pipe', 'pipe', 'inherit']});
  let out = '';
  server.stdout.on('data', data => {
    out += data;
    if (out.split('\n').length > count) { server.stdout.removeAllListeners('data'); done(out); }
  });
  server.stdin.write(rpc(1, 'initialize', {}) + rpc(undefined, 'notifications/initialized', {}) + frames);
  return server.pid;
};
const pid = serve(call('get_team_status', 'get_team_status', {})
  + call('send_message', 'send_message', {to:'leader', content:'reply-marker', mailbox:true})
  + call('report_result', 'report_result', {status:'success', summary:'result-marker',
      presentation:{sink:'casefile', class:'message', case_id:'m78'}}), 4, first =>
  serve(call('get_team_status', 'get_team_status', {}), 2, second =>
    publish('replies', JSON.stringify({pi:process.pid, server:pid, first, second}))));
"#;

/// @TMUX@ is the real client. The gate names what to do once: "hold" or "fail".
const TMUX: &str = r#"#!/bin/sh
root=${0%/*}
case " $* " in *' list-panes '*)
  if [ -e "$root/gate" ] && ps -ww -o args= -p "$PPID" | grep -q ' mcp-tool-once ' && mv "$root/gate" "$root/gated"; then
    [ "$(cat "$root/gated")" = fail ] && exit 1
    : > "$root/held"
    n=0
    while [ ! -e "$root/release" ] && [ $n -lt 3000 ]; do sleep 0.02; n=$((n + 1)); done
  fi ;;
esac
exec '@TMUX@' "$@"
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Start {
    /// The first send completes between the server's state read and its look at the terminal.
    SendMeanwhile,
    /// The same pause, but the first send waits until the server has started.
    PauseOnly,
    /// One tmux call of the starting server fails. Everything after it works.
    OneFailedProbe,
    /// Nothing is held or failed.
    Undisturbed,
}

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn until(what: &str, path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < deadline, "fixture: timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The refused tool calls among these replies.
fn refusals(frames: &str) -> Vec<String> {
    frames
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["id"].is_string() && frame["result"]["isError"] != false)
        .map(|frame| format!("{}: {}", frame["id"], frame["result"]["content"][0]["text"]))
        .collect()
}

fn exercise(start: Start) {
    let env = HermeticTestEnv::for_subprocess_with_leader("m78");
    let sockets = TmuxRoot::new();
    let ws = env.workspace("pi");
    let root = env.root();
    script(&root.join("pi"), PI);
    let tmux = hermetic::fixture_tmux_binary();
    script(
        &root.join("tmux"),
        &TMUX.replace("@TMUX@", tmux.to_str().unwrap()),
    );
    match start {
        Start::SendMeanwhile | Start::PauseOnly => fs::write(root.join("gate"), "hold").unwrap(),
        Start::OneFailedProbe => fs::write(root.join("gate"), "fail").unwrap(),
        Start::Undisturbed => {}
    }
    let path = std::env::join_paths(
        std::iter::once(root.to_owned()).chain(std::env::split_paths(
            &hermetic::path_with_test_binary(std::env::var_os("PATH")),
        )),
    )
    .unwrap();
    let leader = |args: &[&str]| {
        let out = env
            .worker_command(BIN, &ws)
            .env("HOME", env.home())
            .env("PATH", &path)
            .env("TMUX_TMPDIR", sockets.path())
            .args(args)
            .args(["--team", "blue", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture: {args:?}: {out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let row = || {
        let state = fs::read(ws.join(".team/runtime/state.json")).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["teams"]["blue"]["agents"]["worker"]
            .clone()
    };
    let send = || {
        let receipt = leader(&["send", "worker", "first message"]);
        assert_eq!(receipt["status"], "sent", "fixture: {receipt}");
        until("the message in Pi", &ws.join("submitted"));
        assert!(row()["pi_occupant"]["pid"].is_u64(), "fixture: {}", row());
    };

    leader(&[
        "start",
        "worker",
        "--provider",
        "pi",
        "--model",
        "fake/fake-model",
        "--bypass",
        "false",
    ]);
    if matches!(start, Start::SendMeanwhile | Start::PauseOnly) {
        until(
            "the starting server's look at the terminal",
            &root.join("held"),
        );
        let before = row();
        assert_eq!(before["status"], "running", "fixture: {before}");
        assert!(before.get("pi_occupant").is_none(), "fixture: {before}");
        if start == Start::SendMeanwhile {
            send();
        }
        fs::write(root.join("release"), "").unwrap();
    }
    until("the server's replies", &ws.join("replies"));
    if start != Start::SendMeanwhile {
        send();
    }
    assert_eq!(
        root.join("gated").exists(),
        start != Start::Undisturbed,
        "fixture: the gate must act exactly when set"
    );

    let replies: Value = serde_json::from_slice(&fs::read(ws.join("replies")).unwrap()).unwrap();
    let second = refusals(replies["second"].as_str().unwrap());
    assert!(
        second.is_empty(),
        "fixture: the recorded state must allow this Pi: {second:?}"
    );
    assert_eq!(row()["pi_occupant"]["pid"], replies["pi"]);
    let events = fs::read_to_string(ws.join(".team/logs/events.jsonl")).unwrap();
    let started = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|e| e["event"] == "mcp.server_started" && e["pid"] == replies["server"])
        .expect("fixture: mcp.server_started");

    let first = replies["first"].as_str().unwrap();
    for name in TOOLS {
        assert!(
            first.contains(&format!("\"id\":\"{name}\"")),
            "fixture: no {name} reply: {first}"
        );
    }
    let refused = refusals(first);
    assert!(
        refused.is_empty(),
        "{start:?}: the worker's own MCP server refused {} of 3 team tools, while a second server beneath \
         the same Pi was accepted\nstarted: {started}\n{}",
        refused.len(),
        refused.join("\n")
    );
    let stored = team_agent::inbox_store::read(&ws, "leader", 10, Some("blue")).unwrap();
    let messages = stored["messages"].as_array().unwrap();
    for marker in ["reply-marker", "result-marker"] {
        assert!(
            messages
                .iter()
                .any(|m| m["sender"] == json!("worker") && m.to_string().contains(marker)),
            "{start:?}: {marker} did not reach the leader: {stored}"
        );
    }
}

#[test]
fn a_first_message_during_server_start_keeps_the_pi_workers_tools() {
    exercise(Start::SendMeanwhile);
}

#[test]
fn one_failed_terminal_probe_at_start_does_not_disable_the_tools_for_good() {
    exercise(Start::OneFailedProbe);
}

#[test]
fn control_the_same_pause_without_a_message() {
    exercise(Start::PauseOnly);
}

#[test]
fn control_an_undisturbed_start() {
    exercise(Start::Undisturbed);
}
