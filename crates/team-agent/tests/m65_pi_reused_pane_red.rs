// r6-hermetic-static-guard: real-machine isolation. HermeticTestEnv supplies a private HOME and root; every pane
// lives on this test's own tmux socket, whose server starts from env_clear.
//! M65: old records of a pane address must not cost its present Pi its team tools.
//!
//! Before matching a caller, Team Agent tries to rebind every Pi record at the caller's pane address. An old record
//! that cannot be rebound, and does not name this pane process, is passed over and left as it is. It gives nobody an
//! identity and is no conflict. A record that does name this pane process, a pane whose foreground Pi is not certain,
//! and a proven rebind that cannot be written all stay conflicts.
//!
//! The Pi is a node process titled "pi" under the production worker wrapper. The records are written by the test; the
//! commands are the real tool server, with its three tools, and the real CLI, run beneath that Pi in its own pane.
//! "r_" cases state behavior M65 adds; "g_" cases are controls that already hold.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/direct_fixture.rs"]
mod direct_fixture;
#[path = "support/hermetic.rs"]
mod hermetic;

use std::collections::BTreeMap;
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
const NONCE: &str = "m65-live-nonce";
const CONFLICT: &str = "caller conflicts with a team record; the next call checks again";
const NO_CERTAIN_PI: &str =
    "caller could not be verified (foreground Pi); the next call checks again";
const NO_SEAT_RECORD: &str =
    "caller could not be verified (seat record); the next call checks again";
const NO_RECORD: &str = "no team record belongs to this process";

/// Runs one job at a time beneath its own parent. argv: box directory, "pi" or "shell".
const DRIVER: &str = r#"import json, os, signal, subprocess, sys, time, tty
from pathlib import Path
signal.alarm(180)  # bounded lifetime even if the owning test never drops
box, kind = Path(sys.argv[1]), sys.argv[2]
if kind == 'pi':
    tty.setraw(0)
    os.write(1, b'\x1b[?2004h')
    @EDITOR@
def publish(name, text):
    (box / 'tmp').write_text(text)
    (box / 'tmp').rename(box / name)
publish('ready', str(os.getppid()))
n = 0
while box.exists():
    job = box / f'{n}.job'
    if not job.exists():
        time.sleep(0.02)
        continue
    spec = json.loads(job.read_text())
    done = subprocess.run(spec['argv'], input=spec['stdin'].encode(), capture_output=True, cwd=spec['cwd'])
    publish(f'{n}.done', json.dumps(dict(code=done.returncode, stdout=done.stdout.decode(),
                                         stderr=done.stderr.decode())))
    n += 1
"#;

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

/// A process that has ended: its number, and the birth it had.
fn ended() -> (u32, String) {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let birth = process_birth_identity(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    (child.id(), birth)
}

fn request(id: u32, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string() + "\n"
}

fn tool(id: u32, name: &str, arguments: Value) -> String {
    request(
        id,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
}

/// All three tools, as one client sends them. The two messages are answered as ids 2 and 3.
fn all_tools() -> String {
    [
        request(0, "initialize", json!({})),
        tool(1, "get_team_status", json!({})),
        tool(
            2,
            "send_message",
            json!({"to": "leader", "content": "m65-tool", "mailbox": true}),
        ),
        tool(
            3,
            "report_result",
            json!({"status": "success", "summary": "m65-report",
                "presentation": {"sink": "casefile", "class": "message", "case_id": "m65"}}),
        ),
    ]
    .concat()
}

/// The answers by request id, and the body each tool returned.
fn answers(stdout: &str) -> BTreeMap<u64, (bool, Value)> {
    stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|frame| frame["id"] != 0)
        .map(|frame| {
            let text = frame["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("fixture: not a tool answer: {frame}"));
            (
                frame["id"].as_u64().unwrap(),
                (
                    frame["result"]["isError"] == json!(false),
                    serde_json::from_str(text).unwrap(),
                ),
            )
        })
        .collect()
}

/// One pane whose shell runs a Pi and, beside it, a helper that is not the Pi.
struct Rig {
    env: HermeticTestEnv,
    root: PathBuf,
    ws: PathBuf,
    socket: String,
    leader: (String, u32),
    pane: String,
    /// The pane's own process: the wrapper shell.
    shell: u32,
    pi: u32,
}

impl Rig {
    fn new() -> Self {
        let env = HermeticTestEnv::enter("m65");
        let root = env.root().to_path_buf();
        let ws = root.join("ws");
        for dir in ["ws/.team/runtime", "bin", "odd", "pi-box", "shell-box"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("driver.py"),
            DRIVER.replace("@EDITOR@", direct_fixture::PI_EDITOR),
        )
        .unwrap();
        // A real Pi is a node script that titles itself "pi".
        let pi = root.join("bin/pi");
        std::fs::write(
            &pi,
            format!(
                "#!{}\nprocess.title = 'pi';\nconst {{ status }} = require('node:child_process')\
                 .spawnSync({:?}, [{:?}, {:?}, 'pi'], {{ stdio: 'inherit' }});\nprocess.exit(status ?? 1);\n",
                on_path("node").display(),
                on_path("python3"),
                root.join("driver.py"),
                root.join("pi-box"),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Tool calls run the team-agent found on PATH: the build under test.
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        symlink("/bin/sleep", root.join("odd/pi")).unwrap();
        let mut rig = Self {
            socket: root.join("t.sock").to_str().unwrap().to_owned(),
            env,
            root,
            ws,
            leader: (String::new(), 0),
            pane: String::new(),
            shell: 0,
            pi: 0,
        };
        rig.leader = rig.open(
            &["new-session", "-d", "-s", "m65", "-x", "120", "-y", "40"],
            "exec tail -f /dev/null",
        );
        rig.env.register_owned_tmux_socket(rig.socket.as_ref());
        rig.start_pi();
        rig
    }

    fn start_pi(&mut self) {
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
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let wrapper = team_agent::tmux_backend::worker_shell_wrapper_command(
            &argv,
            &self.ws,
            &BTreeMap::from([("PATH".to_owned(), path.into_string().unwrap())]),
            &[],
            "pi",
        );
        let script = format!(
            "'{}' '{}' '{}' shell & {wrapper}",
            on_path("python3").display(),
            self.root.join("driver.py").display(),
            self.root.join("shell-box").display()
        );
        (self.pane, self.shell) = self.open(&["new-window", "-d", "-t", "m65:"], &script);
        self.tmux(&[
            "set-option",
            "-p",
            "-t",
            &self.pane,
            "@team_agent_pane_binding_nonce",
            NONCE,
        ]);
        until("the Pi pane", || {
            ["pi-box", "shell-box"]
                .iter()
                .all(|dir| self.root.join(dir).join("ready").exists())
        });
        until("the wrapper's running receipt", || {
            let status = "#{@team-agent-provider-exit-status}";
            self.tmux(&["display-message", "-p", "-t", &self.pane, status]) == "running"
        });
        let pi = std::fs::read_to_string(self.root.join("pi-box/ready")).unwrap();
        self.pi = pi.parse().unwrap();
        assert_ne!(
            self.pi, self.shell,
            "fixture: the Pi is a child of the pane shell"
        );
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
        let print = ["-P", "-F", "#{pane_id} #{pane_pid}", "sh", "-lc", script];
        let out = self.tmux(&[how, &print].concat());
        let (pane, pid) = out.split_once(' ').unwrap();
        (pane.to_owned(), pid.parse().unwrap())
    }

    /// The seat's own row as its launch published it.
    fn seat_row(&self) -> Value {
        json!({
            "agent_id": SEAT, "owner_team_id": TEAM, "provider": "pi", "status": "running",
            "pane_id": self.pane, "pane_pid": self.shell,
            "pane_birth_identity": process_birth_identity(self.shell).unwrap(),
            "binding_nonce": NONCE, "spawn_epoch": 3, "spawned_at": "2026-12-20T00:00:00+00:00",
            "pi_editor_generation": "m65-editor", "session_id": SESSION, "spawn_cwd": self.ws,
        })
    }

    /// A Pi leader attached at the seat's pane address in an earlier life of it.
    fn old_leader(&self, lifetime: Option<(u32, String)>) -> Value {
        let mut row = json!({
            "status": "attached", "mode": "direct_tmux", "provider": "pi", "session_name": "old",
            "tmux_socket": self.socket, "pane_id": self.pane, "leader_session_uuid": "old-leader",
            "owner_epoch": 1,
        });
        if let Some((pid, birth)) = lifetime {
            row["pane_pid"] = pid.into();
            row["pane_birth_identity"] = birth.into();
        }
        json!({"status": "running", "workspace": self.ws, "tmux_socket": self.socket,
            "agents": {}, "leader_receiver": row})
    }

    /// Another team whose worker row is the seat's own, changed by the given fields.
    fn other_worker(&self, changes: Value) -> Value {
        let mut row = self.seat_row();
        row["agent_id"] = "old-worker".into();
        row["owner_team_id"] = Value::Null;
        for (key, value) in changes.as_object().unwrap() {
            row[key] = value.clone();
        }
        json!({"status": "running", "workspace": self.ws, "tmux_socket": self.socket,
            "agents": {"old-worker": row}})
    }

    /// The live team, with or without the seat, beside the given others.
    fn publish(&self, seat: Option<Value>, others: &[(&str, Value)]) {
        let mut agents = json!({"peer": {"owner_team_id": TEAM, "status": "running"}});
        if let Some(row) = seat {
            agents[SEAT] = row;
        }
        let mut teams = json!({TEAM: {
            "team_id": TEAM, "team_key": TEAM, "status": "running", "workspace": self.ws,
            "tmux_socket": self.socket, "session_name": "m65", "agents": agents,
            "leader_receiver": {"mode": "direct_tmux", "status": "attached",
                "pane_id": self.leader.0, "pane_pid": self.leader.1},
        }});
        for (key, team) in others {
            teams[*key] = team.clone();
        }
        let state = json!({"active_team_key": TEAM, "teams": teams});
        std::fs::write(self.state_path(), state.to_string()).unwrap();
    }

    fn state_path(&self) -> PathBuf {
        self.ws.join(".team/runtime/state.json")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.state_path()).unwrap()).unwrap()
    }

    /// Hand a command to the Pi, or to the helper beside it. Returns where its result will be.
    fn submit(&self, from: &str, argv: Value, stdin: String) -> PathBuf {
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
        until("the caller's command", || done.exists());
        serde_json::from_slice(&std::fs::read(done).unwrap()).unwrap()
    }

    /// A new tool server beneath the Pi, asked for all three tools.
    fn tools(&self) -> BTreeMap<u64, (bool, Value)> {
        let argv = json!(["team-agent", "mcp-server", "--workspace", self.ws]);
        let done = Self::result(&self.submit("pi-box", argv, all_tools()));
        assert_eq!(done["code"], 0, "fixture: tool server: {done}");
        let answers = answers(done["stdout"].as_str().unwrap());
        assert_eq!(answers.len(), 3, "fixture: one answer per tool: {done}");
        answers
    }

    /// A named send from the same Pi, through the command line.
    fn cli(&self, to: &str, text: &str, team: &[&str]) -> Value {
        let send = ["team-agent", "send", to, text, "--mailbox", "--json"];
        Self::result(&self.submit("pi-box", json!([&send, team].concat()), String::new()))
    }

    /// Sender and body of every message stored for a member of the live team.
    fn inbox(&self, recipient: &str) -> Vec<(String, String)> {
        if !self.ws.join(".team/inbox").exists() {
            return Vec::new();
        }
        team_agent::inbox_store::read(&self.ws, recipient, 64, Some(TEAM)).unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["sender"].as_str().unwrap().to_owned(), m.to_string()))
            .collect()
    }

    /// The seat uses every tool and the CLI as itself, and no other team's record changes.
    fn assert_served(&self, others: &[(&str, Value)], why: &str) {
        let tools = self.tools();
        let refused: Vec<_> = tools.iter().filter(|(_, (ok, _))| !ok).collect();
        assert!(refused.is_empty(), "{why}: team tools refused: {refused:?}");
        assert_eq!(tools[&1].1["team_key"], TEAM, "{why}");
        let sent = self.cli("leader", "m65-cli", &[]);
        assert_eq!(sent["code"], 0, "{why}: the CLI must send too: {sent}");
        let stored = self.inbox("leader");
        assert_eq!(stored.len(), 3, "{why}: {stored:?}");
        for text in ["m65-tool", "m65-report", "m65-cli"] {
            assert!(
                stored
                    .iter()
                    .any(|(sender, body)| sender == SEAT && body.contains(text)),
                "{why}: {text} is stored once, from the seat: {stored:?}"
            );
        }
        let state = self.state();
        for (key, team) in others {
            for part in ["agents", "leader_receiver"] {
                assert_eq!(
                    state["teams"][key][part], team[part],
                    "{why}: the old record of {key} must stay as it was"
                );
            }
        }
        let row = &state["teams"][TEAM]["agents"][SEAT];
        assert_eq!(row["pane_pid"], self.shell, "{why}: {row}");
        assert_eq!(row["pi_occupant"]["pid"], self.pi, "{why}: {row}");
    }

    /// A new server has no identity for the stated reason, stores nothing and changes no record.
    fn assert_unbound(&self, hint: &str, why: &str) {
        let before = self.state();
        let tools = self.tools();
        for id in [2, 3] {
            let (ok, body) = &tools[&id];
            assert!(!ok, "{why}: a tool must be refused: {body}");
            assert_eq!(body["reason"], "mcp.scope_refused", "{why}: {body}");
            assert_eq!(body["expected_agent_id"], "<missing>", "{why}: {body}");
            assert_eq!(body["hint"], hint, "{why}: {body}");
        }
        assert!(!tools[&1].0, "{why}: status needs a team: {:?}", tools[&1]);
        assert_eq!(self.inbox("leader"), Vec::new(), "{why}");
        assert_eq!(
            self.state(),
            before,
            "{why}: a refusal must not write state"
        );
    }

    fn served_beside(&self, others: &[(&str, Value)], why: &str) {
        self.publish(Some(self.seat_row()), others);
        self.assert_served(others, why);
    }

    /// Put another process named "pi" on the pane's terminal, beside the seat's Pi.
    fn second_pi(&self, script: &str) {
        let count = || {
            let tty = self.tmux(&["display-message", "-p", "-t", &self.pane, "#{pane_tty}"]);
            let out = Command::new("ps")
                .args(["-t", tty.trim_start_matches("/dev/"), "-o", "comm="])
                .output()
                .unwrap();
            let names = String::from_utf8(out.stdout).unwrap();
            names.lines().filter(|name| name.trim() == "pi").count()
        };
        assert_eq!(count(), 1, "fixture: one Pi at first");
        let script = format!("{script} </dev/null >/dev/null 2>&1 &");
        let done = self.submit("shell-box", json!(["sh", "-c", script]), String::new());
        assert_eq!(Self::result(&done)["code"], 0);
        until("a second process named pi", || count() == 2);
    }
}

// ---- Old records that name another process, or none ----

#[test]
#[serial_test::serial(env)]
fn g_a_seat_alone_on_its_pane_uses_every_tool() {
    Rig::new().served_beside(&[], "no old record");
}

#[test]
#[serial_test::serial(env)]
fn r_an_old_leader_without_a_pid_is_passed_over() {
    let rig = Rig::new();
    rig.served_beside(&[("old", rig.old_leader(None))], "no pane PID");
}

#[test]
#[serial_test::serial(env)]
fn r_an_old_leader_whose_process_ended_is_passed_over() {
    let rig = Rig::new();
    rig.served_beside(&[("old", rig.old_leader(Some(ended())))], "ended process");
}

/// Being alive elsewhere does not tie the record to this caller.
#[test]
#[serial_test::serial(env)]
fn r_an_old_leader_whose_process_lives_outside_this_pane_is_passed_over() {
    let rig = Rig::new();
    let pid = rig.leader.1;
    let elsewhere = (pid, process_birth_identity(pid).unwrap());
    rig.served_beside(
        &[("old", rig.old_leader(Some(elsewhere)))],
        "a live process outside the caller's ancestry",
    );
}

#[test]
#[serial_test::serial(env)]
fn r_an_old_leader_whose_pid_was_reused_is_passed_over() {
    let rig = Rig::new();
    let birth = process_birth_identity(rig.shell).unwrap() + "0";
    rig.served_beside(
        &[("old", rig.old_leader(Some((rig.shell, birth))))],
        "this pane's PID with another birth",
    );
}

#[test]
#[serial_test::serial(env)]
fn r_an_old_worker_still_marked_running_is_passed_over() {
    let rig = Rig::new();
    let (pid, birth) = ended();
    let old = rig.other_worker(json!({
        "pane_pid": pid, "pane_birth_identity": birth, "session_id": OTHER_SESSION, "binding_nonce": "old"
    }));
    rig.served_beside(&[("old", old)], "a crashed team's worker");
}

/// Team keys sort around the live one, so no position hides the seat.
#[test]
#[serial_test::serial(env)]
fn r_several_old_records_on_both_sides_of_the_live_team_are_passed_over() {
    let rig = Rig::new();
    let (pid, birth) = ended();
    let worker = rig.other_worker(json!({
        "pane_pid": pid, "pane_birth_identity": birth, "session_id": OTHER_SESSION
    }));
    rig.served_beside(
        &[
            ("a-no-pid", rig.old_leader(None)),
            ("b-ended", rig.old_leader(Some(ended()))),
            ("y-worker", worker),
            ("z-no-pid", rig.old_leader(None)),
        ],
        "four old records",
    );
}

/// Passing a record over grants nothing: a Pi with no record of its own has no seat.
#[test]
#[serial_test::serial(env)]
fn r_an_old_record_alone_leaves_the_pi_without_a_record_not_in_conflict() {
    let rig = Rig::new();
    rig.publish(None, &[("old", rig.old_leader(Some(ended())))]);
    rig.assert_unbound(NO_RECORD, "only an old record");
}

#[test]
#[serial_test::serial(env)]
fn r_a_pi_with_only_an_old_record_sends_as_operator() {
    let rig = Rig::new();
    rig.publish(None, &[("old", rig.old_leader(None))]);
    let sent = rig.cli("leader", "m65-operator", &["--team", TEAM]);
    assert_eq!(sent["code"], 0, "a named send is not refused: {sent}");
    let stored = rig.inbox("leader");
    assert!(
        stored.len() == 1 && stored[0].0 == "operator" && stored[0].1.contains("m65-operator"),
        "{stored:?}"
    );
}

// ---- A proven Pi whose pane process changed still rebinds ----

/// The seat's own row names an ended pane process, but the Pi resumed the recorded session.
fn restarted_seat(rig: &Rig) -> Value {
    let (pid, birth) = ended();
    let mut row = rig.seat_row();
    row["pane_pid"] = pid.into();
    row["pane_birth_identity"] = birth.into();
    row
}

#[test]
#[serial_test::serial(env)]
fn g_a_proven_pi_rebinds_its_seat_after_the_pane_process_changed() {
    let rig = Rig::new();
    rig.publish(Some(restarted_seat(&rig)), &[]);
    rig.assert_served(&[], "the same session in a new pane process");
}

#[test]
#[serial_test::serial(env)]
fn r_a_proven_pi_rebinds_its_seat_beside_an_old_leader() {
    let rig = Rig::new();
    let others = [("a-old", rig.old_leader(None))];
    rig.publish(Some(restarted_seat(&rig)), &others);
    rig.assert_served(&others, "a rebind beside an old leader");
}

/// The record is this Pi's own, so a failed write is not an old record to pass over.
#[test]
#[serial_test::serial(env)]
fn g_a_proven_rebind_that_cannot_be_written_stays_a_conflict() {
    let rig = Rig::new();
    rig.publish(Some(restarted_seat(&rig)), &[]);
    let runtime = rig.ws.join(".team/runtime");
    let mode = |mode| std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(mode));
    mode(0o555).unwrap();
    let tried = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rig.assert_unbound(NO_SEAT_RECORD, "state cannot be written");
    }));
    mode(0o755).unwrap();
    if let Err(failure) = tried {
        std::panic::resume_unwind(failure);
    }
    rig.assert_served(&[], "the same rebind once state can be written");
}

// ---- Records that name this pane process stay conflicts ----

#[test]
#[serial_test::serial(env)]
fn g_another_team_on_this_pane_process_stays_a_conflict() {
    let rig = Rig::new();
    let birth = process_birth_identity(rig.shell).unwrap();
    let pi_birth = process_birth_identity(rig.pi).unwrap();
    let occupant = json!({"pid": rig.pi, "birth": pi_birth, "session": OTHER_SESSION,
        "socket": rig.socket, "pane": rig.pane, "cwd": rig.ws});
    let mut leader = rig.old_leader(Some((rig.shell, birth)));
    leader["leader_receiver"]["session_id"] = OTHER_SESSION.into();
    for (other, why) in [
        (
            rig.other_worker(json!({"session_id": OTHER_SESSION})),
            "a worker of another session",
        ),
        (
            rig.other_worker(json!({"binding_nonce": "another"})),
            "a worker with another nonce",
        ),
        (
            rig.other_worker(json!({"pi_occupant": occupant})),
            "a worker that recorded another Pi",
        ),
        (
            rig.other_worker(json!({})),
            "a worker identical to the seat",
        ),
        (leader, "a leader of another session"),
    ] {
        // On either side of the live team, and never hidden by an old record.
        for key in ["a-clash", "z-clash"] {
            rig.publish(Some(rig.seat_row()), &[(key, other.clone())]);
            let done = rig.tools();
            for id in [2, 3] {
                let (ok, body) = &done[&id];
                assert!(!ok && body["hint"] == CONFLICT, "{why} ({key}): {body}");
            }
            assert_eq!(rig.inbox("leader"), Vec::new(), "{why} ({key})");
            assert_eq!(
                rig.state()["teams"][key],
                other,
                "{why} ({key}): the record must stay as it was"
            );
        }
    }
}

/// With nobody certain at the terminal, an old record is not passed over.
fn uncertain_pane_stays_a_conflict(second: &str, why: &str) {
    let rig = Rig::new();
    let others = [("old", rig.old_leader(None))];
    rig.second_pi(&second.replace("@ODD@", rig.root.join("odd").to_str().unwrap()));
    rig.publish(None, &others);
    rig.assert_unbound(NO_CERTAIN_PI, &format!("{why}, old record only"));
    rig.publish(Some(rig.seat_row()), &others);
    rig.assert_unbound(NO_CERTAIN_PI, &format!("{why}, beside the seat"));
}

#[test]
#[serial_test::serial(env)]
fn g_two_pi_on_one_pane_stay_a_conflict() {
    uncertain_pane_stays_a_conflict(
        "node -e \"process.title = 'pi'; setTimeout(() => {}, 120000)\"",
        "two Pi",
    );
}

#[test]
#[serial_test::serial(env)]
fn g_a_pi_that_cannot_be_identified_stays_a_conflict() {
    uncertain_pane_stays_a_conflict("PATH='@ODD@' pi 120", "a process only named pi");
}

// ---- A tool server that started without an identity ----

#[test]
#[serial_test::serial(env)]
fn r_a_server_without_an_identity_gains_one_once_the_conflict_is_gone() {
    let rig = Rig::new();
    let clash = rig.other_worker(json!({"binding_nonce": "another"}));
    rig.publish(Some(rig.seat_row()), &[("old", clash)]);
    let ask = |id, text| {
        tool(
            id,
            "send_message",
            json!({"to": "leader", "content": text, "mailbox": true}),
        )
    };
    let script = r#"{ printf '%s' "$1"; until [ -e go ]; do sleep 0.05; done; printf '%s' "$2"; } | team-agent mcp-server --workspace "$PWD" > replies"#;
    let running = rig.submit(
        "pi-box",
        json!([
            "sh",
            "-c",
            script,
            "sh",
            ask(1, "m65-first"),
            ask(2, "m65-second")
        ]),
        String::new(),
    );
    let replies = rig.ws.join("replies");
    let read = || std::fs::read_to_string(&replies).unwrap_or_default();
    until("the first refusal", || read().ends_with('\n'));
    assert_eq!(rig.inbox("leader"), Vec::new(), "nothing was stored");
    rig.publish(Some(rig.seat_row()), &[]);
    std::fs::write(rig.ws.join("go"), "").unwrap();
    assert_eq!(Rig::result(&running)["code"], 0, "fixture: tool server");
    let both = answers(&read());
    let (ok, body) = &both[&1];
    assert!(!ok && body["hint"] == CONFLICT, "request 1: {body}");
    let (ok, body) = &both[&2];
    assert!(ok, "request 2 on the corrected state: {body}");
    let stored = rig.inbox("leader");
    assert!(
        stored.len() == 1 && stored[0].0 == SEAT && stored[0].1.contains("m65-second"),
        "only the second message is stored, from the seat: {stored:?}"
    );
}
