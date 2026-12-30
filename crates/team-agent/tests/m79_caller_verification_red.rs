// r6-hermetic-static-guard: real-machine isolation. HermeticTestEnv supplies a private HOME and root; every pane
// lives on this test's own tmux socket, whose server starts from env_clear.
//! M79: a caller is verified without any setuid program, and a refusal says what kind of refusal it is.
//!
//! A teammate's program may run in a macOS sandbox that allows everything except starting setuid programs such as the
//! system ps. Its team tools must work there, with every old check on the foreground Pi still in force. A refused call
//! says either that the records conflict with the caller or which step could not be verified. The start event and the
//! start receipt keep their old values.
//!
//! The sandbox is the real one, around the seat's program and all it starts. The Pi is a node process titled "pi" under
//! the production worker wrapper; the tool servers and commands are the real ones beneath it. Neighbours on the same
//! terminal are started by a helper outside the sandbox.
//! "r_" cases state behavior M79 adds; "g_" cases are controls that already hold.
#![cfg(target_os = "macos")]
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
use std::process::Command;
use std::time::{Duration, Instant};

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use team_agent_contract::host::process::process_birth_identity;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TEAM: &str = "live";
const SEAT: &str = "worker-a";
const SESSION: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-0000000000b2";
const NONCE: &str = "m79-live-nonce";
const TOOLS: [&str; 3] = ["get_team_status", "send_message", "report_result"];

const CONFLICT: &str = "caller conflicts with a team record; the next call checks again";
const NO_TERMINAL: &str = "caller could not be verified (terminal); the next call checks again";
const NO_CERTAIN_PI: &str =
    "caller could not be verified (foreground Pi); the next call checks again";
const NO_PROCESS_IDENTITY: &str =
    "caller could not be verified (process identity); the next call checks again";
const NO_SESSION_OWNER: &str =
    "caller could not be verified (session owner); the next call checks again";
const NO_SEAT_RECORD: &str =
    "caller could not be verified (seat record); the next call checks again";
/// The start event does not tell the two kinds apart.
const AT_START: &str =
    "caller conflicts with a team record or could not be verified; the next call checks again";

/// Everything is allowed, but macOS starts no setuid program inside any sandbox.
const SANDBOX: &str = "(version 1)(allow default)";
/// The kernel also refuses to list the processes of a terminal.
const NO_LISTING: &str =
    "(version 1)(allow default)(deny sysctl-read (sysctl-name-prefix \"kern.proc.tty\"))";

/// Runs each job as its own child. argv: box directory, "pi", "claude" or "shell".
const DRIVER: &str = r#"import json, os, signal, subprocess, sys, threading, time, tty
from pathlib import Path
signal.alarm(180)  # bounded lifetime even if the owning test never drops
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

/// Puts neighbours on the terminal until told to stop. It stays their parent unless the body says otherwise.
/// argv: the file that says they are there, the file that ends them.
const NEIGHBOUR: &str = r#"import os, signal, subprocess, sys, time
from pathlib import Path
signal.signal(signal.SIGHUP, signal.SIG_IGN)  # stay to end the neighbours when the pane goes away
signal.signal(signal.SIGTTOU, signal.SIG_IGN)
ready, stop, pids, undo = Path(sys.argv[1]), Path(sys.argv[2]), [], []
quiet = dict(stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PI = "process.title = 'pi'; setTimeout(() => {}, 120000)"
def ps(pid, what):
    out = subprocess.run(['/bin/ps', '-ww', '-o', what + '=', '-p', str(pid)], capture_output=True)
    return out.stdout.decode().strip()
def until(probe):
    end = time.time() + 30
    while not probe():
        assert time.time() < end, 'fixture: a neighbour did not appear'
        time.sleep(0.02)
def start(argv, **how):
    child = subprocess.Popen(argv, **quiet, **how)
    pids.append(child.pid)
    return child
def second_pi():
    child = start(['node', '-e', PI])
    until(lambda: ps(child.pid, 'comm') == 'pi')
    return child
try:
@BODY@
    ready.touch()
    end = time.time() + 120
    while ready.exists() and not stop.exists() and time.time() < end:
        time.sleep(0.02)
finally:
    for action in undo:
        action()
    for pid in pids:
        os.kill(pid, signal.SIGKILL)
"#;

/// A Pi that is a child of the helper, and so within the pane's process tree.
const SECOND_PI: &str = "second_pi()";
/// A Pi whose starter has ended: on the terminal and in its foreground, but beneath launchd. The helper ends it by its
/// number, and it ends itself after 120 seconds if the helper cannot. proc_guard's detached() would give it a process
/// group of its own, outside the foreground.
const PI_OUTSIDE_THE_TREE: &str = r#"
starter = 'import sys, subprocess as s; n = s.DEVNULL; print(s.Popen(sys.argv[1:], stdin=n, stdout=n, stderr=n).pid)'
out = subprocess.run([sys.executable, '-c', starter, 'node', '-e', PI], capture_output=True)
pids.append(int(out.stdout))
until(lambda: ps(pids[0], 'comm') == 'pi' and ps(pids[0], 'ppid') == '1')"#;
/// It calls itself pi, but its program is not one a Pi runs in.
const ONLY_NAMED_PI: &str = "start(['pi', '120'], executable='/bin/sleep')";
/// Another process group takes the terminal, so the seat's Pi is in the background.
const TAKE_THE_FOREGROUND: &str = r#"
tty = os.open('/dev/tty', os.O_RDWR)
before = os.tcgetpgrp(tty)
undo.append(lambda: os.tcsetpgrp(tty, before))
front = start(['sleep', '120'], preexec_fn=os.setpgrp)
os.tcsetpgrp(tty, front.pid)
assert os.tcgetpgrp(tty) == front.pid"#;
/// None of these is a Pi: "pi" in a later argument, a longer first word, and a Pi that has ended but was not reaped.
const NO_PI_AMONG_THEM: &str = r#"
start(['node', '-e', 'setTimeout(() => {}, 120000)', 'pi'])
start(['pi-helper', '120'], executable='/bin/sleep')
ended = second_pi()
ended.kill()
until(lambda: ps(ended.pid, 'stat').startswith('Z'))"#;
/// A program that runs as root, whose arguments this user may not read.
const ANOTHER_USERS_PROCESS: &str = r#"
top = start(['/usr/bin/top', '-l', '30', '-s', '5'])
until(lambda: ps(top.pid, 'uid') == '0' and ps(top.pid, 'comm').endswith('top'))"#;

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

/// A process that has ended: its number, and the birth it had.
fn ended() -> (u32, String) {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let birth = process_birth_identity(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    (child.id(), birth)
}

fn call(id: usize, tool: &str, text: &str) -> Value {
    let arguments = match tool {
        "send_message" => json!({"to": "leader", "content": text, "mailbox": true}),
        "report_result" => json!({"status": "success", "summary": text,
            "presentation": {"sink": "casefile", "class": "message", "case_id": "m79"}}),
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

    fn call(&self, tool: &str, text: &str) -> (bool, Value) {
        answer(&self.ask(|id| call(id, tool, text)))
    }
}

/// How the seat is launched.
#[derive(Clone, Copy)]
struct Launch {
    provider: &'static str,
    title: &'static str,
    sandbox: Option<&'static str>,
    /// The pane's own process runs as root, as under a terminal that logs its user in.
    login: bool,
}

const PI: Launch = Launch {
    provider: "pi",
    title: "pi",
    sandbox: None,
    login: false,
};
const CLAUDE: Launch = Launch {
    provider: "claude",
    ..PI
};

impl Launch {
    fn within(self, sandbox: &'static str) -> Self {
        Self {
            sandbox: Some(sandbox),
            ..self
        }
    }
}

/// One pane whose shell runs the seat's program and, beside it, a helper that is never sandboxed.
struct Rig {
    env: HermeticTestEnv,
    launch: Launch,
    root: PathBuf,
    ws: PathBuf,
    socket: String,
    leader: (String, u32),
    pane: String,
    /// The pane's own process.
    carrier: u32,
    /// The seat's program, a child of the pane's process for a Pi.
    program: u32,
    stopped: Cell<bool>,
    files: Cell<u32>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if self.stopped.get() {
            self.signal("-CONT");
        }
    }
}

impl Rig {
    fn new(launch: Launch) -> Self {
        let env = HermeticTestEnv::enter("m79");
        let root = env.root().to_path_buf();
        for dir in ["ws/.team/runtime", "bin", "old", "seat", "shell"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("driver.py"),
            DRIVER.replace("@EDITOR@", direct_fixture::PI_EDITOR),
        )
        .unwrap();
        // A test can make one tmux command fail, or never answer, for the seat's commands.
        let tmux = r#"#!/bin/sh
case "$*" in
*list-panes*) [ -e '@ROOT@/no-panes' ] && exit 1 ;;
*show-options*@team_agent_owner_*) [ -e '@ROOT@/no-owner' ] && exec sleep 30 ;;
esac
exec '@TMUX@' "$@"
"#;
        script(
            &root.join("bin/tmux"),
            &tmux
                .replace("@ROOT@", root.to_str().unwrap())
                .replace("@TMUX@", on_path("tmux").to_str().unwrap()),
        );
        // Tool calls run the team-agent found on PATH: the build under test.
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        symlink("/bin/bash", root.join("old/team-agent")).unwrap();
        let mut rig = Self {
            launch,
            socket: root.join("t.sock").to_str().unwrap().to_owned(),
            ws: root.join("ws"),
            env,
            root,
            leader: (String::new(), 0),
            pane: String::new(),
            carrier: 0,
            program: 0,
            stopped: Cell::new(false),
            files: Cell::new(0),
        };
        let session = ["new-session", "-d", "-s", "m79", "-x", "120", "-y", "40"];
        rig.leader = rig.open(&session, &["sh", "-c", "exec tail -f /dev/null"]);
        rig.env.register_owned_tmux_socket(rig.socket.as_ref());
        // The tags of a session Team Agent opened: a process in it without a seat is a conflict, not an outsider.
        let ws = rig.ws.canonicalize().unwrap();
        for (tag, value) in [
            ("workspace", ws.to_str().unwrap()),
            ("team", TEAM),
            ("generation", "m79"),
        ] {
            let tag = format!("@team_agent_owner_{tag}");
            rig.tmux(&["set-option", "-t", "m79", &tag, value]);
        }
        rig.start_seat();
        rig.assert_sandbox();
        rig
    }

    fn path(&self) -> String {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(self.root.join("bin")).chain(std::env::split_paths(&path));
        std::env::join_paths(dirs).unwrap().into_string().unwrap()
    }

    /// The provider's command: the driver, in the sandbox if there is one.
    fn write_program(&self) {
        let provider = self.launch.provider;
        let driver = [
            on_path("python3"),
            self.root.join("driver.py"),
            self.root.join("seat"),
            provider.into(),
        ]
        .map(|part| part.to_str().unwrap().to_owned());
        let mut argv: Vec<String> = match self.launch.sandbox {
            Some(profile) => ["/usr/bin/sandbox-exec", "-p", profile]
                .map(str::to_owned)
                .to_vec(),
            None => Vec::new(),
        };
        argv.extend(driver);
        let body = if provider == "pi" {
            // A real Pi is a node script that titles itself.
            format!(
                "#!{}\nprocess.title = {:?};\nconst [file, ...args] = {};\n\
                 const {{ status }} = require('node:child_process').spawnSync(file, args, {{ stdio: 'inherit' }});\n\
                 process.exit(status ?? 1);\n",
                on_path("node").display(),
                self.launch.title,
                json!(argv),
            )
        } else {
            let quoted: Vec<_> = argv.iter().map(|part| format!("'{part}'")).collect();
            format!("#!/bin/sh\nexec {}\n", quoted.join(" "))
        };
        script(&self.root.join("bin").join(provider), &body);
    }

    fn start_seat(&mut self) {
        self.write_program();
        let provider = self.launch.provider;
        let argv: &[&str] = if provider == "pi" {
            &[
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
        } else {
            &["claude"]
        };
        let argv: Vec<_> = argv.iter().map(|part| (*part).to_owned()).collect();
        let wrapper = team_agent::tmux_backend::worker_shell_wrapper_command(
            &argv,
            &self.ws,
            &BTreeMap::from([("PATH".to_owned(), self.path())]),
            &[],
            provider,
        );
        let body = format!(
            "PATH='{}' '{}' '{}' '{}' shell & {wrapper}",
            self.path(),
            on_path("python3").display(),
            self.root.join("driver.py").display(),
            self.root.join("shell").display()
        );
        let window = ["new-window", "-d", "-t", "m79:"];
        (self.pane, self.carrier) = if self.launch.login {
            let file = self.root.join("pane.sh");
            std::fs::write(&file, body).unwrap();
            let login = format!(
                "exec /usr/bin/login -fpq \"$(id -un)\" /bin/sh '{}'",
                file.display()
            );
            self.open(&window, &["sh", "-c", &login])
        } else {
            self.open(&window, &["sh", "-lc", &body])
        };
        self.tmux(&[
            "set-option",
            "-p",
            "-t",
            &self.pane,
            "@team_agent_pane_binding_nonce",
            NONCE,
        ]);
        until("the seat's pane", || {
            ["seat", "shell"]
                .iter()
                .all(|from| self.root.join(from).join("ready").exists())
        });
        until("the wrapper's running receipt", || {
            let status = "#{@team-agent-provider-exit-status}";
            self.tmux(&["display-message", "-p", "-t", &self.pane, status]) == "running"
        });
        self.program = std::fs::read_to_string(self.root.join("seat/ready"))
            .unwrap()
            .parse()
            .unwrap();
    }

    /// The seat's commands find the system ps, and cannot start it exactly when they are sandboxed.
    fn assert_sandbox(&self) {
        let probe = "command -v ps; ps -p $$ >/dev/null 2>&1 && echo works || echo refused";
        let done = self.run("seat", json!(["sh", "-c", probe]), "");
        let expected = if self.launch.sandbox.is_some() {
            "/bin/ps\nrefused\n"
        } else {
            "/bin/ps\nworks\n"
        };
        assert_eq!(done["stdout"], expected, "fixture: the sandbox: {done}");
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

    fn open(&self, how: &[&str], command: &[&str]) -> (String, u32) {
        let print = ["-P", "-F", "#{pane_id} #{pane_pid}"];
        let out = self.tmux(&[how, &print, command].concat());
        let (pane, pid) = out.split_once(' ').unwrap();
        (pane.to_owned(), pid.parse().unwrap())
    }

    fn signal(&self, signal: &str) {
        let done = Command::new("/bin/kill")
            .args([signal, &self.program.to_string()])
            .status();
        assert!(done.unwrap().success(), "fixture: kill {signal}");
        self.stopped.set(signal == "-STOP");
    }

    // ---- Records ----

    /// The seat's own row as its launch published it.
    fn seat_row(&self) -> Value {
        // The birth of a process that runs as root was readable to whoever recorded it.
        let birth =
            process_birth_identity(self.carrier).unwrap_or_else(|_| "macos:1700000000:1".into());
        let mut row = json!({
            "agent_id": SEAT, "owner_team_id": TEAM, "provider": self.launch.provider, "status": "running",
            "pane_id": self.pane, "pane_pid": self.carrier, "pane_birth_identity": birth,
            "binding_nonce": NONCE, "spawn_epoch": 3, "spawned_at": "2026-12-20T00:00:00+00:00",
            "spawn_cwd": self.ws,
        });
        if self.launch.provider == "pi" {
            row["pi_editor_generation"] = "m79-editor".into();
            row["session_id"] = SESSION.into();
        }
        row
    }

    /// Another team whose worker is still marked running at this pane.
    fn other_team(&self, changes: Value) -> Value {
        let mut row = self.seat_row();
        row["agent_id"] = "other-worker".into();
        row["owner_team_id"] = Value::Null;
        for (key, value) in changes.as_object().unwrap() {
            row[key] = value.clone();
        }
        json!({"status": "running", "workspace": self.ws, "tmux_socket": self.socket,
            "agents": {"other-worker": row}})
    }

    /// The Pi that ran on this pane before, in a team that was never shut down.
    fn old_pi(&self) -> Value {
        let (pid, birth) = ended();
        self.other_team(
            json!({"provider": "pi", "pane_pid": pid, "pane_birth_identity": birth,
            "session_id": OTHER_SESSION, "binding_nonce": "old"}),
        )
    }

    /// The live team, with or without its seat, beside the given others.
    fn publish(&self, seat: Option<Value>, others: &[(&str, &Value)]) {
        let mut agents = json!({"peer": {"owner_team_id": TEAM, "status": "running"}});
        if let Some(row) = seat {
            agents[SEAT] = row;
        }
        let mut teams = json!({TEAM: {
            "team_id": TEAM, "team_key": TEAM, "status": "running", "workspace": self.ws,
            "tmux_socket": self.socket, "session_name": "m79", "agents": agents,
            "leader_receiver": {"mode": "direct_tmux", "status": "attached",
                "pane_id": self.leader.0, "pane_pid": self.leader.1},
        }});
        for (key, team) in others {
            teams[*key] = (*team).clone();
        }
        let next = self.root.join("state.next");
        std::fs::write(
            &next,
            json!({"active_team_key": TEAM, "teams": teams}).to_string(),
        )
        .unwrap();
        std::fs::rename(next, self.ws.join(".team/runtime/state.json")).unwrap();
    }

    /// The seat alone, or beside old Pi records that sort around it when the seat is not a Pi itself.
    fn publish_usual(&self) {
        let old = self.old_pi();
        let others = [("a-old", &old), ("z-old", &old)];
        let others = if self.launch.provider == "pi" {
            &[]
        } else {
            &others[..]
        };
        self.publish(Some(self.seat_row()), others);
    }

    /// Every worker record of every team. A Pi may be recorded in its own row at any time.
    fn records(&self) -> Value {
        let state = std::fs::read(self.ws.join(".team/runtime/state.json")).unwrap();
        let state: Value = serde_json::from_slice(&state).unwrap();
        let mut records = json!({});
        for (key, team) in state["teams"].as_object().unwrap() {
            records[key] = team["agents"].clone();
        }
        if let Some(row) = records[TEAM].get_mut(SEAT) {
            row.as_object_mut().unwrap().remove("pi_occupant");
        }
        records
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

    // ---- Commands ----

    /// Hand a command to the seat's program, or to the helper beside it. Returns where its result will be.
    fn submit(&self, from: &str, argv: Value, stdin: &str) -> PathBuf {
        let dir = self.root.join(from);
        let n = (0..)
            .find(|n| !dir.join(format!("{n}.job")).exists())
            .unwrap();
        let job = json!({"argv": argv, "stdin": stdin, "cwd": self.ws});
        std::fs::write(dir.join("next"), job.to_string()).unwrap();
        std::fs::rename(dir.join("next"), dir.join(format!("{n}.job"))).unwrap();
        dir.join(format!("{n}.done"))
    }

    fn result(done: &Path) -> Value {
        until("a command's end", || done.exists());
        serde_json::from_slice(&std::fs::read(done).unwrap()).unwrap()
    }

    fn run(&self, from: &str, argv: Value, stdin: &str) -> Value {
        Self::result(&self.submit(from, argv, stdin))
    }

    fn next_file(&self) -> u32 {
        self.files.replace(self.files.get() + 1)
    }

    /// A new tool server beneath the seat's program or the helper, once it has answered initialize.
    fn server(&self, from: &str, env: &[&str]) -> Server {
        let n = self.next_file();
        let requests = self.root.join(format!("{n}.requests"));
        let made = Command::new("mkfifo").arg(&requests).status().unwrap();
        assert!(made.success(), "fixture: mkfifo");
        // Open for both, so that neither side waits for the other.
        let writer = File::options().read(true).write(true).open(&requests);
        let server = Server {
            requests: writer.unwrap(),
            replies: self.root.join(format!("{n}.replies")),
            asked: Cell::new(0),
        };
        let run = r#"exec team-agent mcp-server --workspace "$PWD" < "$1" > "$2""#;
        let mut argv = json!(["env"]);
        let words = argv.as_array_mut().unwrap();
        words.extend(env.iter().map(|word| Value::from(*word)));
        words.extend(["sh", "-c", run, "sh"].map(Value::from));
        words.extend([json!(requests), json!(server.replies)]);
        self.submit(from, argv, "");
        server.ask(|id| json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {}}));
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

    fn cli(&self, text: &str) -> Value {
        let send = json!([
            "team-agent",
            "send",
            "leader",
            text,
            "--team",
            TEAM,
            "--mailbox",
            "--json"
        ]);
        self.run("seat", send, "")
    }

    /// Put processes on the seat's terminal, and wait until they are there. Returns the file that ends them.
    fn neighbours(&self, body: &str) -> (PathBuf, PathBuf) {
        let n = self.next_file();
        let file = |what: &str| self.root.join(format!("{n}.{what}"));
        let body: String = body
            .trim()
            .lines()
            .map(|line| format!("    {line}\n"))
            .collect();
        std::fs::write(file("py"), NEIGHBOUR.replace("@BODY@\n", &body)).unwrap();
        let argv = json!([on_path("python3"), file("py"), file("there"), file("stop")]);
        let done = self.submit("shell", argv, "");
        until("the neighbours", || file("there").exists() || done.exists());
        assert!(
            !done.exists(),
            "fixture: the neighbours: {}",
            Self::result(&done)
        );
        (file("stop"), done)
    }

    fn end((stop, done): (PathBuf, PathBuf)) {
        std::fs::write(stop, "").unwrap();
        let done = Self::result(&done);
        assert_eq!(done["code"], 0, "fixture: the neighbours: {done}");
    }

    // ---- What the caller must see ----

    /// Every tool and the command line work as the seat, each message is stored once, and no other record changes.
    fn assert_served(&self, server: &Server, why: &str) {
        // The seat's own row may note its activity.
        let others = || {
            let mut records = self.records();
            records.as_object_mut().unwrap().remove(TEAM);
            records
        };
        let records = others();
        for tool in TOOLS {
            let text = format!("m79-served-{}-end", self.next_file());
            let before = self.inbox().len();
            let (ok, body) = server.call(tool, &text);
            assert!(ok, "{why}: {tool} was refused: {body}");
            if tool == "get_team_status" {
                assert_eq!(body["team_key"], TEAM, "{why}: {body}");
            } else {
                self.assert_stored_once(&text, before, &format!("{why}: {tool}"));
            }
        }
        let text = format!("m79-served-{}-end", self.next_file());
        let before = self.inbox().len();
        let sent = self.cli(&text);
        assert_eq!(sent["code"], 0, "{why}: the command line: {sent}");
        self.assert_stored_once(&text, before, &format!("{why}: the command line"));
        assert_eq!(others(), records, "{why}: other teams' records stay");
    }

    fn assert_stored_once(&self, text: &str, before: usize, why: &str) {
        let inbox = self.inbox();
        let senders: Vec<_> = inbox
            .iter()
            .filter(|(_, body)| body.contains(text))
            .map(|(sender, _)| sender)
            .collect();
        assert_eq!(senders, [SEAT], "{why}: stored once, from the seat");
        assert_eq!(inbox.len(), before + 1, "{why}: nothing else is stored");
    }

    /// Every tool is refused, with this hint if one is given. Nothing is stored and no record changes.
    fn assert_refused(&self, server: &Server, hint: Option<&str>, why: &str) {
        let before = (self.inbox(), self.records());
        for tool in TOOLS {
            let (ok, body) = server.call(tool, "m79-refused");
            assert!(!ok, "{why}: {tool} must be refused: {body}");
            if tool == "get_team_status" {
                assert!(
                    !body.to_string().contains("\"peer\""),
                    "{why}: a refused status shows no team: {body}"
                );
                continue;
            }
            for (key, value) in [
                ("reason", json!("mcp.scope_refused")),
                ("exc_type", json!("IdentityError")),
                ("status", json!("refused")),
                ("identity_mismatch", json!(true)),
                ("tool", json!(tool)),
                ("expected_agent_id", json!("<missing>")),
            ] {
                assert_eq!(body[key], value, "{why}: {tool}: {key}: {body}");
            }
            if let Some(hint) = hint {
                assert_eq!(body["hint"], hint, "{why}: {tool}: {body}");
            }
        }
        assert_eq!(
            (self.inbox(), self.records()),
            before,
            "{why}: a refusal stores and changes nothing"
        );
    }

    /// A new server is refused from its start, and its start event has the old text for both kinds.
    fn refused_server(&self, from: &str, env: &[&str], hint: Option<&str>, why: &str) -> Server {
        let server = self.server(from, env);
        let started = self.started();
        assert_eq!(started["agent_id"], Value::Null, "{why}: {started}");
        assert_eq!(
            started["hint"], AT_START,
            "{why}: the start event: {started}"
        );
        self.assert_refused(&server, hint, why);
        server
    }
}

// ---- The seat's program runs in a sandbox that starts no setuid program ----

#[test]
#[serial_test::serial(env)]
fn r_a_sandboxed_pi_uses_every_tool_and_the_command_line() {
    let rig = Rig::new(PI.within(SANDBOX));
    rig.publish_usual();
    rig.assert_served(&rig.server("seat", &[]), "a sandboxed Pi");
    let started = rig.started();
    assert!(
        started["agent_id"] == SEAT && started["hint"].is_null(),
        "the start itself must capture the seat: {started}"
    );
}

/// Only the first word of the first argument names a Pi.
#[test]
#[serial_test::serial(env)]
fn r_a_sandboxed_pi_with_a_longer_title_is_the_same_pi() {
    let rig = Rig::new(Launch {
        title: "pi - worker-a",
        ..PI.within(SANDBOX)
    });
    rig.publish_usual();
    rig.assert_served(&rig.server("seat", &[]), "a longer title");
}

#[test]
#[serial_test::serial(env)]
fn r_a_sandboxed_claude_is_served_beside_old_running_pi_records() {
    let rig = Rig::new(CLAUDE.within(SANDBOX));
    rig.publish_usual();
    rig.assert_served(
        &rig.server("seat", &[]),
        "a Claude where another team's Pi was",
    );
}

#[test]
#[serial_test::serial(env)]
fn r_processes_that_are_no_pi_do_not_stand_in_a_sandboxed_seats_way() {
    let rig = Rig::new(PI.within(SANDBOX));
    let others = rig.neighbours(NO_PI_AMONG_THEM);
    rig.publish_usual();
    rig.assert_served(&rig.server("seat", &[]), "neighbours that are no Pi");
    Rig::end(others);
}

/// A foreign process with the short name of node, pi or bun cannot be made without being root, so it is not covered.
#[test]
#[serial_test::serial(env)]
fn r_another_users_process_does_not_stand_in_a_sandboxed_seats_way() {
    for launch in [PI, CLAUDE] {
        let rig = Rig::new(launch.within(SANDBOX));
        let top = rig.neighbours(ANOTHER_USERS_PROCESS);
        rig.publish_usual();
        let why = format!("{} beside a process of root", launch.provider);
        rig.assert_served(&rig.server("seat", &[]), &why);
        Rig::end(top);
    }
}

/// What a server says to its worker about a failed start gives the worker nothing and costs it nothing.
#[test]
#[serial_test::serial(env)]
fn r_a_refused_receipt_of_an_older_server_does_not_bind_a_sandboxed_seat() {
    let rig = Rig::new(PI.within(SANDBOX));
    rig.publish_usual();
    // A process with a real server's argv, which starts the worker and passes the receipt on.
    let server = json!([
        rig.root.join("old/team-agent"),
        "-c",
        "team-agent mcp-tool-once --workspace \"$PWD\"; exit $?",
        "mcp-server",
        "--workspace",
        rig.ws
    ]);
    for (n, receipt) in ["null", "\"Conflict\""].into_iter().enumerate() {
        let text = format!("m79-receipt-{n}-end");
        let input = format!("\0{receipt}\n{}\n", call(7, "send_message", &text));
        let done = rig.run("seat", server.clone(), &input);
        let frame = serde_json::from_str(done["stdout"].as_str().unwrap())
            .unwrap_or_else(|_| panic!("{receipt}: one frame: {done}"));
        let (ok, body) = answer(&frame);
        assert!(ok, "{receipt}: refused: {body}");
        rig.assert_stored_once(&text, n, receipt);
    }
}

#[test]
#[serial_test::serial(env)]
fn g_seats_outside_a_sandbox_are_served_in_the_same_places() {
    for launch in [PI, CLAUDE] {
        let rig = Rig::new(launch);
        let top = rig.neighbours(ANOTHER_USERS_PROCESS);
        let others = rig.neighbours(NO_PI_AMONG_THEM);
        rig.publish_usual();
        rig.assert_served(&rig.server("seat", &[]), launch.provider);
        Rig::end(others);
        Rig::end(top);
    }
}

// ---- The checks on the foreground Pi stay as strict as they were ----

/// Refused for as long as the neighbours are there, and served on the same connection once they are gone.
fn uncertain(launch: Launch, neighbours: &str, hint: Option<&str>, why: &str) {
    let rig = Rig::new(launch);
    let there = rig.neighbours(neighbours);
    rig.publish_usual();
    let server = rig.refused_server("seat", &[], hint, why);
    let sent = rig.cli("m79-refused");
    assert_eq!(sent["code"], 2, "{why}: the command line: {sent}");
    assert!(
        sent.to_string().contains("invalid_caller_tuple"),
        "{why}: the command line keeps its own words: {sent}"
    );
    assert_eq!(rig.inbox(), Vec::new(), "{why}: nothing is stored");
    Rig::end(there);
    rig.assert_served(&server, &format!("{why}, afterwards"));
}

#[test]
#[serial_test::serial(env)]
fn g_two_pi_on_the_terminal_are_refused() {
    uncertain(PI, SECOND_PI, None, "two Pi");
}

#[test]
#[serial_test::serial(env)]
fn r_two_pi_on_a_sandboxed_seats_terminal_leave_the_foreground_pi_unverified() {
    uncertain(PI.within(SANDBOX), SECOND_PI, Some(NO_CERTAIN_PI), "two Pi");
}

#[test]
#[serial_test::serial(env)]
fn g_a_process_only_named_pi_is_refused() {
    uncertain(PI, ONLY_NAMED_PI, None, "a sleep named pi");
}

#[test]
#[serial_test::serial(env)]
fn r_a_process_only_named_pi_leaves_a_sandboxed_seats_foreground_pi_unverified() {
    uncertain(
        PI.within(SANDBOX),
        ONLY_NAMED_PI,
        Some(NO_CERTAIN_PI),
        "a sleep named pi",
    );
}

#[test]
#[serial_test::serial(env)]
fn g_a_pi_in_the_background_is_refused() {
    uncertain(PI, TAKE_THE_FOREGROUND, None, "a background Pi");
}

#[test]
#[serial_test::serial(env)]
fn r_a_sandboxed_pi_in_the_background_is_left_unverified() {
    uncertain(
        PI.within(SANDBOX),
        TAKE_THE_FOREGROUND,
        Some(NO_CERTAIN_PI),
        "a background Pi",
    );
}

#[test]
#[serial_test::serial(env)]
fn g_a_pi_outside_the_panes_process_tree_is_refused() {
    uncertain(
        CLAUDE,
        PI_OUTSIDE_THE_TREE,
        None,
        "a Pi from outside the pane",
    );
}

#[test]
#[serial_test::serial(env)]
fn r_a_pi_outside_the_panes_process_tree_leaves_a_sandboxed_seat_unverified() {
    uncertain(
        CLAUDE.within(SANDBOX),
        PI_OUTSIDE_THE_TREE,
        Some(NO_CERTAIN_PI),
        "a Pi from outside the pane",
    );
}

fn stopped(launch: Launch, hint: Option<&str>) {
    let rig = Rig::new(launch);
    rig.publish_usual();
    rig.signal("-STOP");
    let server = rig.refused_server("seat", &[], hint, "a stopped Pi");
    rig.signal("-CONT");
    rig.assert_served(&server, "the Pi goes on");
}

#[test]
#[serial_test::serial(env)]
fn g_a_stopped_pi_is_refused() {
    stopped(PI, None);
}

#[test]
#[serial_test::serial(env)]
fn r_a_stopped_sandboxed_pi_is_left_unverified() {
    stopped(PI.within(SANDBOX), Some(NO_CERTAIN_PI));
}

/// "No Pi" would let the Claude pass its old records over, and leave the Pi without a record.
fn no_listing(hint: Option<&str>) {
    for launch in [PI, CLAUDE] {
        let rig = Rig::new(launch.within(NO_LISTING));
        rig.publish_usual();
        let why = format!("{}: the terminal cannot be listed", launch.provider);
        rig.refused_server("seat", &[], hint, &why);
    }
}

#[test]
#[serial_test::serial(env)]
fn g_a_terminal_that_cannot_be_listed_is_never_a_terminal_without_a_pi() {
    no_listing(None);
}

#[test]
#[serial_test::serial(env)]
fn r_a_terminal_that_cannot_be_listed_leaves_the_foreground_pi_unverified() {
    no_listing(Some(NO_CERTAIN_PI));
}

// ---- Refusals that are real conflicts ----

fn real_conflicts(launch: Launch, hint: Option<&str>) {
    let rig = Rig::new(launch);
    let refused = |from: &str, env: &[&str], why: &str| {
        rig.refused_server(from, env, hint, why);
    };
    let clash = rig.other_team(json!({"binding_nonce": "another"}));
    for key in ["a-clash", "z-clash"] {
        rig.publish(Some(rig.seat_row()), &[(key, &clash)]);
        refused("seat", &[], "a second live claim");
    }
    let mut row = rig.seat_row();
    let birth = process_birth_identity(rig.program).unwrap() + "0";
    row["pi_occupant"] = json!({"pid": rig.program, "birth": birth, "session": OTHER_SESSION,
        "socket": rig.socket, "pane": rig.pane, "cwd": rig.ws});
    rig.publish(Some(row), &[]);
    refused("seat", &[], "a Pi of another birth and session");
    let mut row = rig.seat_row();
    row["binding_nonce"] = "another".into();
    rig.publish(Some(row), &[]);
    refused("seat", &[], "another launch of the seat");
    rig.publish(None, &[]);
    refused("seat", &[], "a Pi in the team's session without a seat");
    rig.publish_usual();
    refused("shell", &[], "beside the Pi, not beneath it");
    refused("seat", &["TMUX_PANE=%999"], "a pane that does not exist");
    let borrowed = format!("TMUX_PANE={}", rig.leader.0);
    refused("seat", &[&borrowed], "a borrowed pane");
}

#[test]
#[serial_test::serial(env)]
fn g_real_conflicts_are_refused() {
    real_conflicts(PI, None);
}

#[test]
#[serial_test::serial(env)]
fn r_a_real_conflict_is_called_one() {
    real_conflicts(PI, Some(CONFLICT));
}

#[test]
#[serial_test::serial(env)]
fn r_a_real_conflict_is_called_one_inside_a_sandbox_too() {
    real_conflicts(PI.within(SANDBOX), Some(CONFLICT));
}

// ---- Refusals for want of evidence, by the step that failed ----

fn unreadable_terminal(hint: Option<&str>) {
    let rig = Rig::new(PI);
    rig.publish_usual();
    let nowhere = format!("TMUX={},1,0", rig.root.join("none.sock").display());
    rig.refused_server("seat", &["-u", "TMUX"], hint, "no TMUX");
    rig.refused_server("seat", &["TMUX="], hint, "an empty TMUX");
    rig.refused_server("seat", &[&nowhere], hint, "no server at that socket");
    let broken = rig.root.join("no-panes");
    std::fs::write(&broken, "").unwrap();
    let server = rig.refused_server("seat", &[], hint, "tmux does not list its panes");
    std::fs::remove_file(broken).unwrap();
    rig.assert_served(&server, "tmux lists its panes again");
}

#[test]
#[serial_test::serial(env)]
fn g_an_unreadable_terminal_is_refused() {
    unreadable_terminal(None);
}

#[test]
#[serial_test::serial(env)]
fn r_an_unreadable_terminal_is_named() {
    unreadable_terminal(Some(NO_TERMINAL));
}

/// This user may not read the birth of a process that runs as root.
fn unreadable_birth(hint: Option<&str>) {
    let rig = Rig::new(Launch {
        login: true,
        ..CLAUDE
    });
    assert!(
        process_birth_identity(rig.carrier).is_err(),
        "fixture: the birth of the pane's process is unreadable"
    );
    rig.publish(Some(rig.seat_row()), &[]);
    rig.refused_server("seat", &[], hint, "an ancestor whose birth is unreadable");
}

#[test]
#[serial_test::serial(env)]
fn g_an_unreadable_birth_is_refused() {
    unreadable_birth(None);
}

#[test]
#[serial_test::serial(env)]
fn r_an_unreadable_birth_is_named() {
    unreadable_birth(Some(NO_PROCESS_IDENTITY));
}

/// Without a seat, the owner of the session decides whether this is a conflict.
fn unreadable_owner(hint: Option<&str>) {
    let rig = Rig::new(PI);
    rig.publish(None, &[]);
    std::fs::write(rig.root.join("no-owner"), "").unwrap();
    rig.refused_server("seat", &[], hint, "tmux does not tell the session's owner");
}

#[test]
#[serial_test::serial(env)]
fn g_an_unreadable_session_owner_is_refused() {
    unreadable_owner(None);
}

#[test]
#[serial_test::serial(env)]
fn r_an_unreadable_session_owner_is_named() {
    unreadable_owner(Some(NO_SESSION_OWNER));
}

/// The seat's row names an ended pane process, but the Pi resumed the recorded session: a rebind is due.
fn unwritable_record(hint: Option<&str>) {
    let rig = Rig::new(PI);
    let (pid, birth) = ended();
    let mut row = rig.seat_row();
    row["pane_pid"] = pid.into();
    row["pane_birth_identity"] = birth.into();
    rig.publish(Some(row), &[]);
    let runtime = rig.ws.join(".team/runtime");
    let mode = |mode| std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(mode));
    mode(0o555).unwrap();
    let tried = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rig.refused_server("seat", &[], hint, "the rebind cannot be written")
    }));
    mode(0o755).unwrap();
    let server = tried.unwrap_or_else(|failure| std::panic::resume_unwind(failure));
    let (ok, body) = server.call("get_team_status", "");
    assert!(ok, "the rebind once it can be written: {body}");
    rig.assert_served(&server, "after the rebind");
}

#[test]
#[serial_test::serial(env)]
fn g_a_rebind_that_cannot_be_written_is_refused() {
    unwritable_record(None);
}

#[test]
#[serial_test::serial(env)]
fn r_a_rebind_that_cannot_be_written_is_named() {
    unwritable_record(Some(NO_SEAT_RECORD));
}

// ---- What other versions read stays as it was ----

/// Both kinds are one value in the receipt, so a server and a worker of different versions still understand it.
#[test]
#[serial_test::serial(env)]
fn g_the_start_receipt_has_one_value_for_both_kinds() {
    let rig = Rig::new(PI);
    let receipt = || {
        let capture = json!(["team-agent", "mcp-tool-once", "--workspace", rig.ws]);
        rig.run("seat", capture, "\0\n")["stdout"].take()
    };
    let clash = rig.other_team(json!({"binding_nonce": "another"}));
    rig.publish(Some(rig.seat_row()), &[("clash", &clash)]);
    assert_eq!(receipt(), "\"Conflict\"\n", "a real conflict");
    rig.publish_usual();
    let second = rig.neighbours(SECOND_PI);
    assert_eq!(receipt(), "\"Conflict\"\n", "no certain Pi");
    Rig::end(second);
    std::fs::write(rig.root.join("no-panes"), "").unwrap();
    assert_eq!(receipt(), "\"Conflict\"\n", "no terminal");
}
