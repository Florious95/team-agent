// r6-hermetic-static-guard: real-machine isolation. HermeticTestEnv supplies a private HOME and root; every pane
// lives on this test's own tmux socket, whose server starts from env_clear.
//! M78: a start check that failed or was overtaken must not cost a Pi its team tools.
//!
//! A tool server that captured no identity when it started is checked again on every call, against the processes and
//! records of that moment. A Pi recorded by another command during the check is judged on the state after that write.
//! An identity that was captured is never captured again, however stale it is.
//!
//! The Pi is a node process titled "pi" under the production worker wrapper, and the servers and commands are the real
//! ones beneath it. The tmux first on the Pi's PATH passes every call on. Once, when a test arms it, it first lets
//! another real command record the Pi, or fails that one probe; both land inside the check, without any timing.
//! "r_" cases state behavior M78 adds; "g_" cases are controls that already hold.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/direct_fixture.rs"]
mod direct_fixture;
#[path = "support/hermetic.rs"]
mod hermetic;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use team_agent_contract::host::process::process_birth_identity;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TEAM: &str = "live";
const SEAT: &str = "worker-a";
const SESSION: &str = "00000000-0000-4000-8000-0000000000a1";
const NONCE: &str = "m78-live-nonce";
const CONFLICT: &str =
    "caller conflicts with a team record or could not be verified; the next call checks again";
/// What the conflict hint has always begun with. The controls check no more of it.
const CONFLICT_START: &str = "caller conflicts with a team record";
const NO_RECORD: &str = "no team record belongs to this process";
const UNREADABLE: &str = "runtime state could not be read";
const TOOLS: [&str; 3] = ["get_team_status", "send_message", "report_result"];

/// Runs each job as its own child, so an open tool server does not hold up the next. argv: box directory, "pi" or
/// "shell". It outlives a hang-up, as the children of a killed Pi can.
const DRIVER: &str = r#"import json, os, signal, subprocess, sys, threading, time, tty
from pathlib import Path
signal.alarm(180)  # bounded lifetime even if the owning test never drops
signal.signal(signal.SIGHUP, signal.SIG_IGN)
box, kind = Path(sys.argv[1]), sys.argv[2]
if kind == 'pi':
    tty.setraw(0)
    os.write(1, b'\x1b[?2004h')
    @EDITOR@
def publish(name, text):
    (box / (name + '.tmp')).write_text(text)
    (box / (name + '.tmp')).rename(box / name)
def run(n, spec):
    done = subprocess.run(spec['argv'], input=spec['stdin'].encode(), capture_output=True, cwd=spec['cwd'])
    publish(f'{n}.done', json.dumps(dict(code=done.returncode, stdout=done.stdout.decode(),
                                         stderr=done.stderr.decode())))
publish('ready', str(os.getppid()))
n = 0
while box.exists():
    job = box / f'{n}.job'
    if not job.exists():
        time.sleep(0.02)
        continue
    threading.Thread(target=run, args=(n, json.loads(job.read_text())), daemon=True).start()
    n += 1
"#;

/// The tmux the Pi's commands find. The first pane listing after a test armed it runs the armed script first.
const TMUX: &str = r#"#!/bin/sh
case "$*" in
*list-panes*)
    if mv '@ROOT@/armed' '@ROOT@/fired' 2>/dev/null; then . '@ROOT@/fired'; fi ;;
esac
exec '@TMUX@' "$@"
"#;

/// Another command, a real capture beneath the same Pi, records the Pi while the armed check is under way.
const RECORD_THE_PI: &str = r#"printf '\0\n' | '@ROOT@/bin/team-agent' mcp-tool-once --workspace '@ROOT@/ws' > '@ROOT@/recorded'"#;
const FAIL_THE_PROBE: &str = "exit 1";

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "fixture: timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("fixture: {name} is required"))
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A tools/call for the leader's mailbox, or for the status.
fn call(id: usize, tool: &str, text: &str) -> Value {
    let arguments = match tool {
        "send_message" => json!({"to": "leader", "content": text, "mailbox": true}),
        "report_result" => json!({"status": "success", "summary": text,
            "presentation": {"sink": "casefile", "class": "message", "case_id": "m78"}}),
        _ => json!({}),
    };
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": arguments}})
}

/// Whether a tool succeeded, and the body it returned.
fn answer(frame: &Value) -> (bool, Value) {
    let text = frame["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a tool must answer, not fail: {frame}"));
    (
        frame["result"]["isError"] == json!(false),
        serde_json::from_str(text).unwrap(),
    )
}

/// A tool server whose connection stays open, so that a test can act between two calls.
struct Server {
    requests: File,
    replies: PathBuf,
    asked: Cell<usize>,
    /// Set when the test started the server itself, outside every pane.
    own: Option<Child>,
}

impl Server {
    fn ask(&self, frame: impl FnOnce(usize) -> Value) -> Value {
        let n = self.asked.get();
        self.asked.set(n + 1);
        (&self.requests)
            .write_all(format!("{}\n", frame(n)).as_bytes())
            .unwrap();
        let read = || std::fs::read_to_string(&self.replies).unwrap_or_default();
        until("the tool server's answer", || {
            read().matches('\n').count() > n
        });
        let frame: Value = serde_json::from_str(read().lines().nth(n).unwrap()).unwrap();
        assert_eq!(frame["id"], n, "fixture: one answer per request: {frame}");
        frame
    }

    fn method(&self, method: &str) -> Value {
        self.ask(|id| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {}}))
    }

    fn call(&self, tool: &str, text: &str) -> (bool, Value) {
        answer(&self.ask(|id| call(id, tool, text)))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(child) = &mut self.own {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// One pane whose shell runs the seat's Pi and, beside it, a helper that is not the Pi.
struct Rig {
    env: HermeticTestEnv,
    root: PathBuf,
    ws: PathBuf,
    socket: String,
    leader: (String, u32),
    /// Names the boxes of the Pi now on the pane.
    life: String,
    pane: String,
    /// The pane's own process: the wrapper shell.
    shell: u32,
    pi: u32,
    files: Cell<u32>,
}

impl Rig {
    fn new() -> Self {
        let env = HermeticTestEnv::enter("m78");
        let root = env.root().to_path_buf();
        for dir in ["ws/.team/runtime", "bin", "old"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let driver = root.join("driver.py");
        std::fs::write(
            &driver,
            DRIVER.replace("@EDITOR@", direct_fixture::PI_EDITOR),
        )
        .unwrap();
        // A real Pi is a node script that titles itself "pi".
        let pi = format!(
            "#!{}\nprocess.title = 'pi';\nconst {{ status }} = require('node:child_process')\
             .spawnSync({:?}, [{driver:?}, process.env.M78_BOX, 'pi'], {{ stdio: 'inherit' }});\n\
             process.exit(status ?? 1);\n",
            on_path("node").display(),
            on_path("python3"),
        );
        script(&root.join("bin/pi"), &pi);
        let tmux = TMUX.replace("@ROOT@", root.to_str().unwrap());
        script(
            &root.join("bin/tmux"),
            &tmux.replace("@TMUX@", on_path("tmux").to_str().unwrap()),
        );
        // Tool calls run the team-agent found on PATH: the build under test.
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        symlink("/bin/bash", root.join("old/team-agent")).unwrap();
        let mut rig = Self {
            socket: root.join("t.sock").to_str().unwrap().to_owned(),
            ws: root.join("ws"),
            env,
            root,
            leader: (String::new(), 0),
            life: String::new(),
            pane: String::new(),
            shell: 0,
            pi: 0,
            files: Cell::new(0),
        };
        let session = ["new-session", "-d", "-s", "m78", "-x", "120", "-y", "40"];
        rig.leader = rig.open(&session, "exec tail -f /dev/null");
        rig.env.register_owned_tmux_socket(rig.socket.as_ref());
        // The tags of a session Team Agent opened: a process in it without a seat is a conflict, not an outsider.
        let ws = rig.ws.canonicalize().unwrap();
        for (tag, value) in [
            ("workspace", ws.to_str().unwrap()),
            ("team", TEAM),
            ("generation", "m78"),
        ] {
            rig.tmux(&[
                "set-option",
                "-t",
                "m78",
                &format!("@team_agent_owner_{tag}"),
                value,
            ]);
        }
        rig.start_pi("first", &["new-window", "-d", "-t", "m78:"]);
        rig
    }

    fn path(&self) -> String {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(self.root.join("bin")).chain(std::env::split_paths(&path));
        std::env::join_paths(dirs).unwrap().into_string().unwrap()
    }

    fn start_pi(&mut self, life: &str, how: &[&str]) {
        self.life = life.to_owned();
        for from in ["pi", "shell"] {
            std::fs::create_dir_all(self.mailbox(from)).unwrap();
        }
        let argv = [
            "pi",
            "-e",
            "team-agent.ts",
            "--append-system-prompt",
            "You are a worker.",
            "--session-dir",
            "sessions",
            "--session-id",
            SESSION,
            "--name",
            SEAT,
        ]
        .map(str::to_owned);
        let env = BTreeMap::from([
            ("PATH".to_owned(), self.path()),
            (
                "M78_BOX".to_owned(),
                self.mailbox("pi").to_str().unwrap().to_owned(),
            ),
        ]);
        let wrapper = team_agent::tmux_backend::worker_shell_wrapper_command(
            &argv,
            &self.ws,
            &env,
            &[],
            "pi",
        );
        let script = format!(
            "PATH='{}' '{}' '{}' '{}' shell & {wrapper}",
            self.path(),
            on_path("python3").display(),
            self.root.join("driver.py").display(),
            self.mailbox("shell").display()
        );
        (self.pane, self.shell) = self.open(how, &script);
        self.tmux(&[
            "set-option",
            "-p",
            "-t",
            &self.pane,
            "@team_agent_pane_binding_nonce",
            NONCE,
        ]);
        until("the Pi pane", || {
            ["pi", "shell"]
                .iter()
                .all(|from| self.mailbox(from).join("ready").exists())
        });
        until("the wrapper's running receipt", || {
            let status = "#{@team-agent-provider-exit-status}";
            self.tmux(&["display-message", "-p", "-t", &self.pane, status]) == "running"
        });
        self.pi = std::fs::read_to_string(self.mailbox("pi").join("ready"))
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(
            self.pi, self.shell,
            "fixture: the Pi is a child of the pane shell"
        );
    }

    fn mailbox(&self, from: &str) -> PathBuf {
        self.root.join(format!("{}-{from}", self.life))
    }

    fn tmux(&self, args: &[&str]) -> String {
        let mut command = Command::new("tmux");
        command
            .env_clear()
            .env("HOME", self.env.home())
            .env("SHELL", "/bin/sh");
        for key in ["PATH", "TMPDIR", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let out = command
            .args(["-f", "/dev/null", "-S", &self.socket])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn open(&self, how: &[&str], script: &str) -> (String, u32) {
        let out = if how[0] == "respawn-pane" {
            self.tmux(&[how, &["sh", "-lc", script]].concat());
            self.tmux(&[
                "display-message",
                "-p",
                "-t",
                &self.pane,
                "#{pane_id} #{pane_pid}",
            ])
        } else {
            self.tmux(
                &[
                    how,
                    &["-P", "-F", "#{pane_id} #{pane_pid}", "sh", "-lc", script],
                ]
                .concat(),
            )
        };
        let (pane, pid) = out.split_once(' ').unwrap();
        (pane.to_owned(), pid.parse().unwrap())
    }

    // ---- Records ----

    /// The seat's own row as its launch published it, before any command recorded the Pi.
    fn seat_row(&self) -> Value {
        json!({
            "agent_id": SEAT, "owner_team_id": TEAM, "provider": "pi", "status": "running",
            "pane_id": self.pane, "pane_pid": self.shell,
            "pane_birth_identity": process_birth_identity(self.shell).unwrap(),
            "binding_nonce": NONCE, "spawn_epoch": 3, "spawned_at": "2026-12-20T00:00:00+00:00",
            "pi_editor_generation": "m78-editor", "session_id": SESSION, "spawn_cwd": self.ws,
        })
    }

    /// The live team, with or without its seat.
    fn publish(&self, seat: Option<Value>) {
        let mut agents = json!({"peer": {"owner_team_id": TEAM, "status": "running"}});
        if let Some(row) = seat {
            agents[SEAT] = row;
        }
        self.write_state(&json!({"active_team_key": TEAM, "teams": {TEAM: {
            "team_id": TEAM, "team_key": TEAM, "status": "running", "workspace": self.ws,
            "tmux_socket": self.socket, "session_name": "m78", "agents": agents,
            "leader_receiver": {"mode": "direct_tmux", "status": "attached",
                "pane_id": self.leader.0, "pane_pid": self.leader.1},
        }}}));
    }

    fn state_path(&self) -> PathBuf {
        self.ws.join(".team/runtime/state.json")
    }

    fn write_state(&self, state: &Value) {
        let next = self.root.join("state.next");
        std::fs::write(&next, state.to_string()).unwrap();
        std::fs::rename(next, self.state_path()).unwrap();
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.state_path()).unwrap()).unwrap()
    }

    /// The seat with its Pi on record, so that a later check has nothing left to write. Returns that state.
    fn settled(&self) -> Value {
        self.publish(Some(self.seat_row()));
        let capture = json!(["team-agent", "mcp-tool-once", "--workspace", self.ws]);
        let done = self.run("pi", capture, "\0\n".into());
        assert!(
            done["stdout"].as_str().unwrap().contains(SEAT),
            "fixture: a healthy capture: {done}"
        );
        self.assert_recorded("fixture");
        self.state()
    }

    /// The given state beside another live claim on the seat's own pane process.
    fn clash(&self, state: &Value) -> Value {
        let mut row = self.seat_row();
        row["agent_id"] = "other-worker".into();
        row["owner_team_id"] = Value::Null;
        row["binding_nonce"] = "another".into();
        let mut state = state.clone();
        state["teams"]["other"] = json!({"status": "running", "workspace": self.ws, "tmux_socket": self.socket,
            "agents": {"other-worker": row}});
        state
    }

    fn assert_recorded(&self, why: &str) {
        let row = &self.state()["teams"][TEAM]["agents"][SEAT];
        assert_eq!(
            row["pi_occupant"]["pid"], self.pi,
            "{why}: the seat records its live Pi: {row}"
        );
    }

    /// Sender and body of every message left for the leader.
    fn inbox(&self) -> Vec<(String, String)> {
        if !self.ws.join(".team/inbox").exists() {
            return Vec::new();
        }
        team_agent::inbox_store::read(&self.ws, "leader", 64, Some(TEAM)).unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["sender"].as_str().unwrap().to_owned(), m.to_string()))
            .collect()
    }

    /// The senders of the messages with this text.
    fn senders(&self, text: &str) -> Vec<String> {
        self.inbox()
            .into_iter()
            .filter(|(_, body)| body.contains(text))
            .map(|(sender, _)| sender)
            .collect()
    }

    // ---- Commands ----

    fn arm(&self, what: &str) {
        let body = what.replace("@ROOT@", self.root.to_str().unwrap());
        std::fs::write(self.root.join("armed.next"), body).unwrap();
        std::fs::rename(self.root.join("armed.next"), self.root.join("armed")).unwrap();
    }

    fn assert_fired(&self) {
        assert!(
            self.root.join("fired").exists(),
            "fixture: the check listed the panes"
        );
        assert!(!self.root.join("armed").exists(), "fixture: it fired once");
    }

    fn assert_other_command_recorded(&self) {
        self.assert_fired();
        let recorded = std::fs::read_to_string(self.root.join("recorded")).unwrap();
        assert!(
            recorded.contains(SEAT),
            "fixture: the other command captured the seat: {recorded}"
        );
    }

    /// Hand a command to the Pi, or to the helper beside it. Returns where its result will be.
    fn submit(&self, from: &str, argv: Value, stdin: String) -> PathBuf {
        let dir = self.mailbox(from);
        let n = (0..)
            .find(|n| !dir.join(format!("{n}.job")).exists())
            .unwrap();
        let job = json!({"argv": argv, "stdin": stdin, "cwd": self.ws});
        std::fs::write(dir.join("next"), job.to_string()).unwrap();
        std::fs::rename(dir.join("next"), dir.join(format!("{n}.job"))).unwrap();
        dir.join(format!("{n}.done"))
    }

    fn run(&self, from: &str, argv: Value, stdin: String) -> Value {
        let done = self.submit(from, argv, stdin);
        until("the caller's command", || done.exists());
        serde_json::from_slice(&std::fs::read(done).unwrap()).unwrap()
    }

    /// The two ends of a new server's connection.
    fn connection(&self) -> (PathBuf, Server) {
        let n = self.files.get();
        self.files.set(n + 1);
        let requests = self.root.join(format!("{n}.requests"));
        assert!(
            Command::new("mkfifo")
                .arg(&requests)
                .status()
                .unwrap()
                .success(),
            "fixture: mkfifo"
        );
        // Open for both, so that neither side waits for the other.
        let writer = File::options()
            .read(true)
            .write(true)
            .open(&requests)
            .unwrap();
        let replies = self.root.join(format!("{n}.replies"));
        (
            requests,
            Server {
                requests: writer,
                replies,
                asked: Cell::new(0),
                own: None,
            },
        )
    }

    /// A new tool server beneath the Pi, or beneath the helper beside it, once it has answered initialize.
    fn server(&self, from: &str) -> Server {
        let (requests, server) = self.connection();
        let run = r#"exec team-agent mcp-server --workspace "$PWD" < "$1" > "$2""#;
        self.submit(
            from,
            json!(["sh", "-c", run, "sh", requests, server.replies]),
            String::new(),
        );
        server.method("initialize");
        server
    }

    /// The start event of the newest tool server.
    fn started(&self) -> Value {
        let log = std::fs::read_to_string(self.ws.join(".team/logs/events.jsonl")).unwrap();
        log.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .rfind(|event| event["event"] == "mcp.server_started")
            .expect("fixture: the server's start event")
    }

    /// A server that captured nothing when it started, for want of one probe.
    fn server_after_a_failed_probe(&self) -> Server {
        self.arm(FAIL_THE_PROBE);
        let server = self.server("pi");
        self.assert_fired();
        let started = self.started();
        assert_eq!(
            started["agent_id"],
            Value::Null,
            "fixture: the start captured nobody: {started}"
        );
        server
    }

    // ---- What the caller must see ----

    /// Every tool works on this connection as the seat, and each message is stored once.
    fn assert_served(&self, server: &Server, tools: [&str; 3], text: &str, why: &str) {
        for tool in tools {
            let (before, state) = (self.inbox(), self.state());
            let text = format!("{text}-{tool}");
            let (ok, body) = server.call(tool, &text);
            assert!(ok, "{why}: {tool} was refused: {body}");
            if tool == "get_team_status" {
                assert_eq!(
                    body["team_key"], TEAM,
                    "{why}: the status is the seat's own team: {body}"
                );
                assert_eq!(
                    (self.inbox(), self.state()),
                    (before, state),
                    "{why}: the status only reads"
                );
            } else {
                assert_eq!(
                    self.senders(&text),
                    [SEAT],
                    "{why}: {tool} is stored once, from the seat"
                );
                assert_eq!(
                    self.inbox().len(),
                    before.len() + 1,
                    "{why}: {tool} stores nothing else"
                );
            }
        }
        self.assert_recorded(why);
    }

    /// Every tool is refused on this connection, twice. Nothing is stored and no record changes.
    fn assert_refused(&self, server: &Server, hint: &str, why: &str) {
        let before = (self.inbox(), self.state());
        for tool in TOOLS.iter().chain(&TOOLS) {
            let (ok, body) = server.call(tool, "m78-refused");
            assert!(!ok, "{why}: {tool} must be refused: {body}");
            if *tool == "get_team_status" {
                assert!(
                    !body.to_string().contains("\"peer\""),
                    "{why}: a refused status shows no team: {body}"
                );
            } else {
                assert_eq!(body["reason"], "mcp.scope_refused", "{why}: {tool}: {body}");
                assert_eq!(
                    body["expected_agent_id"], "<missing>",
                    "{why}: {tool}: {body}"
                );
                let given = body["hint"].as_str().unwrap_or_default();
                assert!(given.starts_with(hint), "{why}: {tool}: {body}");
            }
        }
        assert_eq!(
            (self.inbox(), self.state()),
            before,
            "{why}: a refusal stores and changes nothing"
        );
    }
}

// ---- Another command records the Pi during the check ----

#[test]
#[serial_test::serial(env)]
fn r_tools_work_when_another_command_records_the_pi_during_the_start() {
    let rig = Rig::new();
    rig.publish(Some(rig.seat_row()));
    rig.arm(RECORD_THE_PI);
    let server = rig.server("pi");
    rig.assert_other_command_recorded();
    let started = rig.started();
    assert!(
        started["agent_id"] == SEAT && started["hint"].is_null(),
        "the start itself must capture the seat: {started}"
    );
    rig.assert_served(&server, TOOLS, "m78-overtaken", "recorded during the start");
}

/// The same overtaken check in the command line must not turn the worker into an operator.
#[test]
#[serial_test::serial(env)]
fn r_a_command_line_send_is_signed_by_the_worker_when_another_command_records_the_pi() {
    let rig = Rig::new();
    rig.publish(Some(rig.seat_row()));
    rig.arm(RECORD_THE_PI);
    let send = json!([
        "team-agent",
        "send",
        "leader",
        "m78-cli",
        "--team",
        TEAM,
        "--mailbox",
        "--json"
    ]);
    let sent = rig.run("pi", send, String::new());
    rig.assert_other_command_recorded();
    assert_eq!(sent["code"], 0, "the send must be stored: {sent}");
    assert_eq!(
        rig.senders("m78-cli"),
        [SEAT],
        "the message is the worker's own"
    );
    assert_eq!(rig.inbox().len(), 1, "one message");
}

// ---- The start check failed, and the caller is healthy afterwards ----

/// The server recovers on its first call, whichever tool that is, and keeps what it had listed.
fn recovers_with(tools: [&str; 3]) {
    let rig = Rig::new();
    rig.settled();
    let server = rig.server_after_a_failed_probe();
    let listed = server.method("tools/list")["result"].take();
    assert_eq!(
        listed["tools"].as_array().unwrap().len(),
        3,
        "fixture: {listed}"
    );
    rig.assert_served(
        &server,
        tools,
        "m78-recovered",
        "a start probe that failed once",
    );
    assert_eq!(
        server.method("tools/list")["result"],
        listed,
        "the tool list stays as it was given"
    );
}

#[test]
#[serial_test::serial(env)]
fn r_a_refused_start_recovers_when_the_status_comes_first() {
    recovers_with(["get_team_status", "send_message", "report_result"]);
}

#[test]
#[serial_test::serial(env)]
fn r_a_refused_start_recovers_when_a_message_comes_first() {
    recovers_with(["send_message", "report_result", "get_team_status"]);
}

#[test]
#[serial_test::serial(env)]
fn r_a_refused_start_recovers_when_a_report_comes_first() {
    recovers_with(["report_result", "get_team_status", "send_message"]);
}

/// Nothing found by one call is kept for the next.
#[test]
#[serial_test::serial(env)]
fn r_a_conflict_is_refused_for_as_long_as_it_lasts_and_no_longer() {
    let rig = Rig::new();
    let settled = rig.settled();
    let clash = rig.clash(&settled);
    rig.write_state(&clash);
    let server = rig.server("pi");
    rig.assert_refused(&server, CONFLICT_START, "a second live claim");
    rig.write_state(&settled);
    rig.assert_served(&server, TOOLS, "m78-first", "the claim is gone");
    rig.write_state(&clash);
    rig.assert_refused(&server, CONFLICT_START, "the claim is back");
    rig.write_state(&settled);
    rig.assert_served(&server, TOOLS, "m78-second", "the claim is gone again");
}

#[test]
#[serial_test::serial(env)]
fn r_the_conflict_hint_admits_a_failed_check_and_a_later_one() {
    let rig = Rig::new();
    rig.write_state(&rig.clash(&rig.settled()));
    let server = rig.server("pi");
    assert_eq!(rig.started()["hint"], CONFLICT, "the start event");
    for tool in ["send_message", "report_result"] {
        let (ok, body) = server.call(tool, "m78-hint");
        assert!(!ok && body["hint"] == CONFLICT, "{tool}: {body}");
    }
    assert_eq!(rig.inbox(), Vec::new());
}

/// The hint is the reason of this call, not the one the server started with.
#[test]
#[serial_test::serial(env)]
fn r_each_refusal_names_the_reason_its_own_check_found() {
    let rig = Rig::new();
    let settled = rig.settled();
    let hint = |server: &Server| {
        let (ok, body) = server.call("send_message", "m78-reason");
        assert!(!ok && body["expected_agent_id"] == "<missing>", "{body}");
        body["hint"].as_str().unwrap().to_owned()
    };
    std::fs::write(rig.state_path(), "{").unwrap();
    let server = rig.server("pi");
    assert_eq!(hint(&server), UNREADABLE, "state cannot be read");
    rig.write_state(&rig.clash(&settled));
    let given = hint(&server);
    assert!(
        given.starts_with(CONFLICT_START),
        "a second live claim: {given}"
    );
    // Without its tags the session belongs to nobody, so a Pi without a seat is no conflict.
    rig.tmux(&[
        "set-option",
        "-u",
        "-t",
        "m78",
        "@team_agent_owner_workspace",
    ]);
    rig.publish(None);
    assert_eq!(hint(&server), NO_RECORD, "no seat");
    assert_eq!(rig.inbox(), Vec::new(), "nothing was stored");
    rig.write_state(&settled);
    rig.assert_served(&server, TOOLS, "m78-reasons", "the seat is back");
}

/// A server that was already running hands its old receipt to the new worker found on PATH.
#[test]
#[serial_test::serial(env)]
fn r_an_empty_or_refused_receipt_of_an_older_server_recovers() {
    let rig = Rig::new();
    rig.settled();
    // A process with a real server's argv, which starts the worker and passes the receipt on.
    let server = json!([
        rig.root.join("old/team-agent"),
        "-c",
        "team-agent mcp-tool-once --workspace \"$PWD\"; exit $?",
        "mcp-server",
        "--workspace",
        rig.ws
    ]);
    for receipt in [
        "null",
        "\"Conflict\"",
        "\"Missing\"",
        "\"Ambiguous\"",
        "\"Unreadable\"",
    ] {
        for tool in TOOLS {
            let text = format!("m78-{}-{tool}-end", receipt.trim_matches('"'));
            let done = rig.run(
                "pi",
                server.clone(),
                format!("\0{receipt}\n{}\n", call(7, tool, &text)),
            );
            let frame: Value = serde_json::from_str(done["stdout"].as_str().unwrap())
                .unwrap_or_else(|_| panic!("{receipt}: {tool} must answer with one frame: {done}"));
            let (ok, body) = answer(&frame);
            assert!(ok, "{receipt}: {tool} was refused: {body}");
            if tool == "get_team_status" {
                assert_eq!(body["team_key"], TEAM, "{receipt}: {body}");
            } else {
                assert_eq!(
                    rig.senders(&text),
                    [SEAT],
                    "{receipt}: {tool} is stored once, from the seat"
                );
            }
        }
    }
    assert_eq!(rig.inbox().len(), 10, "two messages for each receipt");
}

// ---- Controls: what must stay refused ----

#[test]
#[serial_test::serial(env)]
fn g_a_healthy_start_serves_every_tool() {
    let rig = Rig::new();
    rig.publish(Some(rig.seat_row()));
    rig.assert_served(
        &rig.server("pi"),
        TOOLS,
        "m78-healthy",
        "nothing in the way",
    );
}

/// The case the old rule was made for: a refused server must not become the pane's next member.
#[test]
#[serial_test::serial(env)]
fn g_a_refused_server_of_an_earlier_pi_never_becomes_the_next_one() {
    let mut rig = Rig::new();
    rig.settled();
    let old = rig.server_after_a_failed_probe();
    let (old_pi, old_birth) = (rig.pi, process_birth_identity(rig.pi).unwrap());
    let pane = rig.pane.clone();
    rig.start_pi("second", &["respawn-pane", "-k", "-t", &pane]);
    until("the end of the earlier Pi", || {
        process_birth_identity(old_pi).ok().as_ref() != Some(&old_birth)
    });
    assert_eq!(rig.pane, pane, "fixture: the same pane address");
    rig.publish(Some(rig.seat_row()));
    rig.assert_served(&rig.server("pi"), TOOLS, "m78-next", "the next Pi");
    rig.assert_refused(&old, CONFLICT_START, "a server of the earlier Pi");
}

/// The pane's own shell is above this server too, but the seat's Pi is not.
#[test]
#[serial_test::serial(env)]
fn g_a_server_beside_the_pi_on_its_pane_stays_refused() {
    let rig = Rig::new();
    rig.settled();
    let beside = rig.server("shell");
    rig.assert_refused(&beside, CONFLICT_START, "beside the Pi");
    rig.assert_served(&rig.server("pi"), TOOLS, "m78-beneath", "beneath the Pi");
    rig.assert_refused(&beside, CONFLICT_START, "beside the Pi, after it worked");
}

/// A new server on the same state is served, so only the rule against a second capture refuses this one.
#[test]
#[serial_test::serial(env)]
fn g_a_captured_identity_that_went_stale_is_never_captured_again() {
    let rig = Rig::new();
    rig.settled();
    let server = rig.server("pi");
    rig.assert_served(&server, TOOLS, "m78-captured", "before the seat changed");
    let mut state = rig.state();
    state["teams"][TEAM]["agents"][SEAT]["spawn_epoch"] = 4.into();
    rig.write_state(&state);
    let before = rig.inbox();
    for tool in TOOLS.iter().chain(&TOOLS) {
        let (ok, body) = server.call(tool, "m78-stale");
        assert!(
            !ok && body.to_string().contains("member binding changed"),
            "{tool}: {body}"
        );
    }
    assert_eq!(
        (rig.inbox(), rig.state()),
        (before, state),
        "a refusal stores and changes nothing"
    );
    rig.assert_served(
        &rig.server("pi"),
        TOOLS,
        "m78-renewed",
        "a new server on the changed seat",
    );
}

/// A captured identity counts only from the tool server that started the worker.
#[test]
#[serial_test::serial(env)]
fn g_a_captured_identity_handed_over_by_no_tool_server_is_not_accepted() {
    let rig = Rig::new();
    rig.settled();
    let worker = json!(["team-agent", "mcp-tool-once", "--workspace", rig.ws]);
    let captured = rig.run("pi", worker.clone(), "\0\n".into());
    let receipt = captured["stdout"].as_str().unwrap().trim();
    assert!(
        receipt.contains(SEAT),
        "fixture: a captured identity: {captured}"
    );
    let done = rig.run(
        "pi",
        worker,
        format!("\0{receipt}\n{}\n", call(1, "send_message", "m78-forged")),
    );
    assert!(
        done["code"] != 0 && done["stdout"] == "",
        "the worker must stop without an answer: {done}"
    );
    assert_eq!(rig.inbox(), Vec::new(), "nothing was stored");
}

#[test]
#[serial_test::serial(env)]
fn g_a_stopped_seat_is_refused_on_every_call() {
    let rig = Rig::new();
    let mut state = rig.settled();
    for status in ["stopped", "removed"] {
        state["teams"][TEAM]["agents"][SEAT]["status"] = status.into();
        rig.write_state(&state);
        rig.assert_refused(&rig.server("pi"), CONFLICT_START, status);
    }
}

#[test]
#[serial_test::serial(env)]
fn g_an_unrelated_process_with_a_borrowed_pane_is_refused_on_every_call() {
    let rig = Rig::new();
    rig.settled();
    let (requests, mut server) = rig.connection();
    let tmux = rig.tmux(&[
        "display-message",
        "-p",
        "-t",
        &rig.pane,
        "#{socket_path},#{pid},0",
    ]);
    let child = Command::new(rig.root.join("bin/team-agent"))
        .args(["mcp-server", "--workspace"])
        .arg(&rig.ws)
        .current_dir(&rig.ws)
        .env_clear()
        .env("HOME", rig.env.home())
        .env("PATH", rig.path())
        .env("TMUX", tmux)
        .env("TMUX_PANE", &rig.pane)
        .stdin(Stdio::from(File::open(requests).unwrap()))
        .stdout(Stdio::from(File::create(&server.replies).unwrap()))
        .spawn()
        .unwrap();
    server.own = Some(child);
    server.method("initialize");
    rig.assert_refused(&server, CONFLICT_START, "outside the pane");
}
