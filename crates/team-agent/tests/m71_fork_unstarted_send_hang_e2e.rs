//! A verified Pi fork must actually launch its editor and accept the first live send.
//! Only Pi is scripted. Real CLI, private tmux panes and real session capture throughout.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::{proc_guard::TmuxRoot, HermeticTestEnv};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");

// The editor publishes readiness only after exec. A resumed Pi reads the actual fork
// snapshot; only a complete terminal paste followed by Enter counts as submission.
const PI: &str = r#"#!/usr/bin/env node
process.title = 'pi';
const fs = require('node:fs'), path = require('node:path');
const args = process.argv.slice(2);
if (args.includes('--version')) { console.log('1.6.0'); process.exit(0); }
if (args.includes('--list-models')) { console.log('provider model\nfixture test-model'); process.exit(0); }
const arg = flag => args[args.indexOf(flag) + 1];
const name = arg('--name'), extension = arg('-e');
const first = file => fs.readFileSync(file, 'utf8').split('\n')[0];
const config = JSON.parse(first(extension).split(' = ')[1].replace(/;$/, ''));
let id, session;
if (args.includes('--session')) {
  session = arg('--session');
  id = JSON.parse(first(session)).id;
} else {
  id = arg('--session-id');
  const dir = arg('--session-dir'), timestamp = new Date().toISOString();
  fs.mkdirSync(dir, {recursive:true});
  const header = {type:'session', version:3, cwd:process.cwd(), id, timestamp};
  session = path.join(dir, id + '.jsonl');
  fs.writeFileSync(session, JSON.stringify(header) + '\n');
}
fs.writeFileSync(name + '.launched', id);
process.stdin.setRawMode(true);
const border = '─'.repeat(60);
process.stdout.write(`\x1b[?2004h\r\n${border}\r\n\r\n${border}\r\n ~/fixture  0%/200k  test-model`);
fs.writeFileSync(path.join(path.dirname(extension), 'editor-submit-ready'), config.editorSubmitGeneration);
let input = '';
process.stdin.on('data', data => {
  input += data;
  if (input.startsWith('\x1b[200~') && input.endsWith('\x1b[201~\r')) {
    const message = {role:'user', content:input.slice(6, -7)};
    const turn = {type:'message', id:name, parentId:null, timestamp:new Date().toISOString(), message};
    fs.appendFileSync(session, JSON.stringify(turn) + '\n');
    fs.writeFileSync(name + '.submitted', message.content);
  }
});
setTimeout(() => process.exit(1), 100000);
"#;

fn receipt(out: Output) -> Value {
    assert!(out.status.success(), "CLI failed: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("not JSON: {out:?}"))
}

// Observe the actual tmux wait client on this pane's tty, not the wrapper's
// command string (which contains wait-for even after the signal was sent).
fn publish_waiter(team: &Value, row: &Value) -> Option<String> {
    let tty = Command::new(hermetic::fixture_tmux_binary())
        .args([
            "-S",
            team["tmux_socket"].as_str()?,
            "display-message",
            "-p",
            "-t",
            row["pane_id"].as_str()?,
            "#{pane_tty}",
        ])
        .output()
        .ok()?;
    let tty = String::from_utf8(tty.stdout).ok()?;
    let tty = tty.trim().strip_prefix("/dev/")?;
    let ps = Command::new("ps")
        .args(["-ww", "-t", tty, "-o", "ppid=,args="])
        .output()
        .ok()?;
    let pid = row["pane_pid"].as_u64()?.to_string();
    let channel = format!(
        "wait-for team-agent-publish-{}",
        row["pi_editor_generation"].as_str()?
    );
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .find(|line| line.split_whitespace().next() == Some(&pid) && line.ends_with(&channel))
        .map(str::to_owned)
}

fn exercise(fork: bool) {
    let env = HermeticTestEnv::for_subprocess_with_leader("m71");
    let sockets = TmuxRoot::new();
    let ws = env.workspace("pi");
    let pi = env.root().join("pi");
    fs::write(&pi, PI).unwrap();
    fs::set_permissions(pi, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!(
        "{}:{}",
        env.root().display(),
        std::env::var("PATH").unwrap()
    );
    let scope = [
        "--workspace",
        ws.to_str().unwrap(),
        "--team",
        "qa",
        "--json",
    ];
    let leader = |args: &[&str]| {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&ws)
            .args(args)
            .args(scope)
            .env("PATH", &path);
        env.configure_command(&mut cmd);
        hermetic::remove_actions_job_env(&mut cmd);
        cmd.env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CODING_AGENT_SESSION_DIR")
            .env("TMPDIR", sockets.path());
        sockets.configure(&mut cmd);
        cmd.output().unwrap()
    };
    let send = |name: &str, text: &str| {
        // Spawn the operator CLI directly so the watchdog owns the real send PID.
        let start = Instant::now();
        let mut child = Command::new(BIN)
            .env_clear()
            .current_dir(&ws)
            .env("PATH", &path)
            .env("HOME", env.home())
            .env("TMUX_TMPDIR", sockets.path())
            .env("TMPDIR", sockets.path())
            .args(["send", name, text, "--detail"])
            .args(scope)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Allow the production 60s readiness deadline to return its real receipt.
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() >= Duration::from_secs(72) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = leader(&["stop"]);
                panic!("send to {name} exceeded 72s");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let result = receipt(child.wait_with_output().unwrap());
        let submitted = ws.join(format!("{name}.submitted"));
        let deadline = Instant::now() + Duration::from_secs(2);
        let received = || fs::read_to_string(&submitted).is_ok_and(|input| input.contains(text));
        while result["status"] == "sent" && !received() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let launched = fs::read_to_string(ws.join(format!("{name}.launched"))).ok();
        let state: Value =
            serde_json::from_slice(&fs::read(ws.join(".team/runtime/state.json")).unwrap())
                .unwrap();
        let team = &state["teams"]["qa"];
        let row = &team["agents"][name];
        let waiter = publish_waiter(team, row);
        if waiter.is_some()
            || launched.is_none()
            || result["status"] != "sent"
            || result["delivery"] != "physical"
            || !received()
        {
            let elapsed = start.elapsed();
            let _ = leader(&["stop"]);
            panic!("{name}: send after {elapsed:?}; state={}, Pi session={launched:?}, blocked={waiter:?}, receipt={result}", row["status"]);
        }
        launched.unwrap()
    };
    receipt(leader(&[
        "start",
        "analyst",
        "--provider",
        "pi",
        "--model",
        "fixture/test-model",
        "--role",
        "Answer questions.",
    ]));
    let source = send("analyst", "source-question");
    if fork {
        let report = receipt(leader(&[
            "agent",
            "fork",
            "analyst",
            "--as",
            "reviewer",
            "--label",
            "Question one",
        ]));
        assert!(
            report["ok"] == true
                && report["status"] == "forked"
                && report["backing_state"] == "verified",
            "{report}"
        );
        assert_eq!(report["source_session_id"], source);
        assert_ne!(report["new_session_id"], source);
        let child = send("reviewer", "fork-question");
        assert_eq!(report["new_session_id"], child);
    }
    receipt(leader(&["stop"]));
}

#[test]
fn control_started_pi_accepts_live_send() {
    exercise(false);
}

#[test]
fn verified_fork_releases_pi_and_delivers_first_send() {
    exercise(true);
}
