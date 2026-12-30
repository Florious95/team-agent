//! M79: a seat inside a macOS sandbox must keep its team tools.
//!
//! `sandbox-exec` refuses setuid programs even under `(allow default)`, and the system `ps` is setuid root.
//! On 68edb1a2 the tool server runs `ps` to look for the Pi in its caller's pane. When `ps` cannot start, every
//! call from that pane is refused as a caller conflict: a Pi's own calls, and those of a Claude whose pane address
//! is still named by another team's old Pi record.
//!
//! r6-hermetic-static-guard: real-machine isolation. Every command runs inside HermeticTestEnv with a private
//! HOME, a private TMUX server directory and no inherited TEAM_AGENT_WORKSPACE or caller identity.
//! Only the providers are scripted, and no model is called. The CLI, the tool server, tmux and the sandbox are
//! real. Never put a copy of `ps` on PATH here: a copy is not setuid, so the sandbox runs it and hides the defect.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::{proc_guard::TmuxRoot, HermeticTestEnv};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use team_agent_contract::host::process::process_birth_identity;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TOOLS: [&str; 3] = ["get_team_status", "send_message", "report_result"];

/// As Pi does: connect the tool server at startup and keep it, then call the tools once a message arrives.
const PI: &str = r#"#!/usr/bin/env node
process.title = 'pi';
const args = process.argv.slice(2);
if (args.includes('--version')) { console.log('1.8.0'); process.exit(0); }
if (args.includes('--list-models')) { console.log('provider model\nfake fake-model'); process.exit(0); }
setTimeout(() => process.exit(1), 150000);
const fs = require('node:fs'), path = require('node:path'), { spawn, spawnSync } = require('node:child_process');
const extension = args[args.indexOf('-e') + 1];
const config = JSON.parse(fs.readFileSync(extension, 'utf8').split('\n')[0].split(' = ')[1].replace(/;$/, ''));
const publish = (name, text) => { fs.writeFileSync(name + '.tmp', text); fs.renameSync(name + '.tmp', name); };
const server = spawn(config.command, config.args, {stdio:['pipe', 'pipe', 'inherit']});
const ps = spawnSync('ps', ['-p', String(process.pid)]);
let out = '', typed = '';
server.stdout.on('data', data => {
  out += data;
  if (out.split('\n').length > 4) publish('replies', JSON.stringify(
    {caller:process.pid, server:server.pid, ps:ps.error ? ps.error.code : ps.status, out}));
});
server.stdin.write(fs.readFileSync(path.join(__dirname, 'hello')));
const border = '─'.repeat(60);
process.stdin.setRawMode(true);
process.stdin.on('data', data => {
  typed += data;
  if (typed.startsWith('\x1b[200~') && typed.endsWith('\x1b[201~\r')) {
    typed = '';
    server.stdin.write(fs.readFileSync(path.join(__dirname, 'calls')));
  }
});
process.stdout.write('\x1b[?2004h\r\n' + border + '\r\n\r\n' + border + '\r\n ~/fixture  0%/200k  fake-model');
publish(path.join(path.dirname(extension), 'editor-submit-ready'), config.editorSubmitGeneration);
"#;

/// Waits until the test has written the records, then connects the tool server and calls the tools.
const CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, signal, subprocess, sys, time, tty
from pathlib import Path

if "--version" in sys.argv:
    print("2.1.354 (Claude Code)")
    sys.exit(0)
signal.alarm(150)
config = Path(sys.argv[sys.argv.index("--mcp-config") + 1])
server = json.loads(config.read_text())["mcpServers"]["team_orchestrator"]
tty.setraw(0)
rule = "─" * 80
os.write(1, (f"\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[HClaude Code v2.1.354\r\n\r\n{rule}\r\n❯ \r\n{rule}").encode())
while not Path("ready").exists():
    time.sleep(0.02)
try:
    ps = subprocess.run(["ps", "-p", str(os.getpid())], capture_output=True).returncode
except PermissionError:
    ps = "EPERM"
here = Path(__file__).parent
child = subprocess.Popen([server["command"], *server["args"]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
out, _ = child.communicate((here / "hello").read_text() + (here / "calls").read_text(), timeout=90)
Path("replies.tmp").write_text(json.dumps(dict(caller=os.getpid(), server=child.pid, ps=ps, out=out)))
os.replace("replies.tmp", "replies")
signal.pause()
"#;

fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn call(name: &str, arguments: Value) -> String {
    json!({"jsonrpc": "2.0", "id": name, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}})
    .to_string()
        + "\n"
}

/// The product must meet the machine's own `ps`, whose setuid bit is what the macOS sandbox refuses.
fn assert_system_ps(path: &std::ffi::OsStr) {
    let ps = std::env::split_paths(path)
        .map(|dir| dir.join("ps"))
        .find(|file| file.is_file())
        .expect("fixture: ps is required");
    assert!(
        ["/bin/ps", "/usr/bin/ps"]
            .iter()
            .any(|own| ps == Path::new(own)),
        "fixture: PATH must resolve the system ps, not {}",
        ps.display()
    );
    #[cfg(target_os = "macos")]
    assert_ne!(
        fs::metadata(&ps).unwrap().permissions().mode() & 0o4000,
        0,
        "fixture: the system ps is no longer setuid; this case proves nothing"
    );
}

/// A Pi seat of another team, still marked running at `live`'s pane address. Its process has ended.
fn old_pi_team(ws: &Path, team: &Value, live: &Value) -> Value {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let birth = process_birth_identity(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    json!({"team_id": "old", "team_key": "old", "workspace": ws, "status": "running",
        "tmux_socket": team["tmux_socket"], "session_name": "old", "agents": {"former": {
            "agent_id": "former", "owner_team_id": "old", "provider": "pi", "status": "running",
            "pane_id": live["pane_id"], "pane_pid": child.id(), "pane_birth_identity": birth,
            "session_id": "00000000-0000-4000-8000-0000000000a1", "spawn_cwd": ws}}})
}

struct Case {
    provider: &'static str,
    sandboxed: bool,
    old_pi_record: bool,
}

fn exercise(case: Case) {
    let env = HermeticTestEnv::for_subprocess_with_leader("m79");
    let sockets = TmuxRoot::new();
    let ws = env.workspace("seat");
    let real: PathBuf = env.root().join("real");
    fs::create_dir(&real).unwrap();
    let client = real.join(case.provider);
    script(&client, if case.provider == "pi" { PI } else { CLAUDE });
    fs::write(
        real.join("hello"),
        "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{}}\n\
         {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
    )
    .unwrap();
    let report = json!({"status": "success", "summary": "result-marker",
        "presentation": {"sink": "casefile", "class": "message", "case_id": "m79"}});
    let message = json!({"to": "leader", "content": "reply-marker", "mailbox": true});
    fs::write(
        real.join("calls"),
        [json!({}), message, report]
            .into_iter()
            .zip(TOOLS)
            .map(|(arguments, name)| call(name, arguments))
            .collect::<String>(),
    )
    .unwrap();
    // The same wrapper with and without the sandbox. Each exec keeps the provider's PID.
    let sandbox = if case.sandboxed {
        "/usr/bin/sandbox-exec -p '(version 1)(allow default)' "
    } else {
        ""
    };
    script(
        &env.root().join(case.provider),
        &format!("#!/bin/sh\nexec {sandbox}'{}' \"$@\"\n", client.display()),
    );
    let path = std::env::join_paths(std::iter::once(env.root().to_owned()).chain(
        std::env::split_paths(&hermetic::path_with_test_binary(std::env::var_os("PATH"))),
    ))
    .unwrap();
    assert_system_ps(&path);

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
    let state = ws.join(".team/runtime/state.json");
    let read = || serde_json::from_slice::<Value>(&fs::read(&state).unwrap()).unwrap();
    let (model, bypass) = if case.provider == "pi" {
        ("fake/fake-model", "false")
    } else {
        ("claude-opus-5-6", "true")
    };
    leader(&[
        "start",
        "worker",
        "--provider",
        case.provider,
        "--model",
        model,
        "--bypass",
        bypass,
    ]);
    let mut snapshot = read();
    let live = snapshot["teams"]["blue"]["agents"]["worker"].clone();
    assert_eq!(live["status"], "running", "fixture: {live}");
    if case.old_pi_record {
        let old = old_pi_team(&ws, &snapshot["teams"]["blue"], &live);
        let teams = snapshot["teams"].as_object_mut().unwrap();
        teams.shift_insert(0, "old".into(), old);
        fs::write(&state, snapshot.to_string()).unwrap();
    }
    fs::write(ws.join("ready"), "").unwrap();
    if case.provider == "pi" {
        // Delivery runs outside the sandbox and records this Pi, so its seat is known before it calls.
        let receipt = leader(&["send", "worker", "first message"]);
        assert_eq!(receipt["status"], "sent", "fixture: {receipt}");
    }
    let deadline = Instant::now() + Duration::from_secs(100);
    while !ws.join("replies").exists() {
        assert!(Instant::now() < deadline, "fixture: no replies");
        std::thread::sleep(Duration::from_millis(20));
    }

    let replies: Value = serde_json::from_slice(&fs::read(ws.join("replies")).unwrap()).unwrap();
    let expected = if case.sandboxed {
        json!("EPERM")
    } else {
        json!(0)
    };
    assert_eq!(replies["ps"], expected, "fixture: the seat's own ps");
    if case.provider == "pi" {
        let row = &read()["teams"]["blue"]["agents"]["worker"];
        assert_eq!(
            row["pi_occupant"]["pid"], replies["caller"],
            "fixture: the seat on record is this Pi: {row}"
        );
    }
    let events = fs::read_to_string(ws.join(".team/logs/events.jsonl")).unwrap();
    let started = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|e| e["event"] == "mcp.server_started" && e["pid"] == replies["server"])
        .expect("fixture: mcp.server_started");
    let frames: Vec<Value> = replies["out"]
        .as_str()
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let refused: Vec<String> = TOOLS
        .iter()
        .map(|name| {
            frames
                .iter()
                .find(|frame| frame["id"] == *name)
                .unwrap_or_else(|| panic!("fixture: no {name} reply: {replies}"))
        })
        .filter(|frame| frame["result"]["isError"] != false)
        .map(|frame| format!("{}: {}", frame["id"], frame["result"]["content"][0]["text"]))
        .collect();
    assert!(
        refused.is_empty(),
        "the {} seat was refused {} of 3 team tools (sandboxed: {}, old Pi record: {})\nstarted: {started}\n{}",
        case.provider,
        refused.len(),
        case.sandboxed,
        case.old_pi_record,
        refused.join("\n")
    );
    let stored = team_agent::inbox_store::read(&ws, "leader", 10, Some("blue")).unwrap();
    let messages = stored["messages"].as_array().unwrap();
    for marker in ["reply-marker", "result-marker"] {
        assert!(
            messages
                .iter()
                .any(|m| m["sender"] == "worker" && m.to_string().contains(marker)),
            "{marker} did not reach the leader: {stored}"
        );
    }
}

#[test]
#[cfg(target_os = "macos")]
fn a_sandboxed_pi_keeps_its_team_tools() {
    exercise(Case {
        provider: "pi",
        sandboxed: true,
        old_pi_record: false,
    });
}

#[test]
fn control_the_same_pi_without_a_sandbox() {
    exercise(Case {
        provider: "pi",
        sandboxed: false,
        old_pi_record: false,
    });
}

#[test]
#[cfg(target_os = "macos")]
fn a_sandboxed_claude_is_not_refused_over_an_old_pi_record_of_its_pane() {
    exercise(Case {
        provider: "claude",
        sandboxed: true,
        old_pi_record: true,
    });
}

#[test]
fn control_the_same_claude_and_record_without_a_sandbox() {
    exercise(Case {
        provider: "claude",
        sandboxed: false,
        old_pi_record: true,
    });
}

#[test]
#[cfg(target_os = "macos")]
fn control_a_sandboxed_claude_without_the_old_record() {
    exercise(Case {
        provider: "claude",
        sandboxed: true,
        old_pi_record: false,
    });
}
