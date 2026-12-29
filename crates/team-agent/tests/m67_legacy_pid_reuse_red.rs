// r6-hermetic-static-guard: HermeticTestEnv supplies a private HOME and root; every pane lives on this test's own tmux
// socket, whose server starts from env_clear.
//! M67: an old record whose process number now belongs to this caller must not cost the caller its identity.
//!
//! Records written before births were stamped name their process by number alone. Such a record is passed over once
//! time proves the number was reused: the process started more than 120 seconds after the record's own time. That time
//! is "spawned_at"; a leader record without one uses "attached_at", then "claimed_at". The status of the record and
//! whether it still has a pane prove nothing. A record that cannot be proved old stays a conflict.
//!
//! The caller is a real process in its own tmux pane. It runs the real tool server and the real CLI. The test writes
//! the records, and dates them from the birth of that process instead of waiting for a number to be recycled.
//! "r_" cases state behavior M67 adds; "g_" cases are controls that already hold.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/direct_fixture.rs"]
mod direct_fixture;
#[path = "support/hermetic.rs"]
mod hermetic;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use team_agent_contract::host::process::process_birth_identity;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TEAM: &str = "live";
const SEAT: &str = "worker-a";
const SESSION: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-0000000000b2";
const NONCE: &str = "m67-live-nonce";
const CONFLICT: &str =
    "caller conflicts with a team record or could not be verified; the next call checks again";
const NO_RECORD: &str = "no team record belongs to this process";
/// A pane number this private tmux server never hands out.
const OLD_PANE: &str = "%999";
/// Sixty days, in milliseconds.
const LONG_AGO: i64 = 60 * 24 * 3600 * 1000;
/// Elsewhere than macOS the start of a process is only known to the second.
const SLACK: i64 = if cfg!(target_os = "macos") { 0 } else { 10_000 };

/// Runs one job at a time as a child of the pane's process. argv: box directory, "pi" or "plain".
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
publish('ready', '')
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
        assert!(Instant::now() < deadline, "fixture: timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("fixture: {name} is required"))
}

/// When a process started. A macOS birth is that moment to the microsecond.
fn started(birth: &str) -> DateTime<Utc> {
    let parts: Vec<_> = birth.split(':').collect();
    match parts.as_slice() {
        ["macos", seconds, micros] => {
            DateTime::from_timestamp(seconds.parse().unwrap(), micros.parse::<u32>().unwrap() * 1000).unwrap()
        }
        _ => Utc::now(),
    }
}

fn tell_leader(id: u32, text: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "send_message",
        "arguments": {"to": "leader", "content": text, "mailbox": true}}})
    .to_string()
        + "\n"
}

/// Whether a tool call succeeded, and the body it returned.
fn answer(line: &str) -> (bool, Value) {
    let frame: Value = serde_json::from_str(line).unwrap();
    let text = frame["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("fixture: not a tool answer: {frame}"));
    (frame["result"]["isError"] == json!(false), serde_json::from_str(text).unwrap())
}

/// The live team's worker process in its own pane, and the records the test publishes.
struct Rig {
    env: HermeticTestEnv,
    root: PathBuf,
    ws: PathBuf,
    socket: String,
    provider: &'static str,
    leader: (String, u32),
    pane: String,
    pid: u32,
    birth: String,
    start: DateTime<Utc>,
    sent: Cell<u32>,
}

impl Rig {
    /// A Claude worker. Nothing about its records is particular to its provider.
    fn new() -> Self {
        Self::with("claude")
    }

    fn with(provider: &'static str) -> Self {
        let env = HermeticTestEnv::enter("m67r");
        let root = env.root().to_path_buf();
        for dir in ["ws/.team/runtime", "bin", "box"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("driver.py"), DRIVER.replace("@EDITOR@", direct_fixture::PI_EDITOR)).unwrap();
        // Tool calls run the team-agent found on PATH: the build under test.
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        let mut rig = Self {
            socket: root.join("t.sock").to_str().unwrap().to_owned(),
            ws: root.join("ws"),
            env,
            root,
            provider,
            leader: (String::new(), 0),
            pane: String::new(),
            pid: 0,
            birth: String::new(),
            start: Utc::now(),
            sent: Cell::new(0),
        };
        let session = ["new-session", "-d", "-s", "m67", "-x", "120", "-y", "40"];
        rig.leader = rig.open(&session, "exec tail -f /dev/null");
        rig.env.register_owned_tmux_socket(rig.socket.as_ref());
        let script = if provider == "pi" { rig.pi_script() } else { rig.plain_script() };
        (rig.pane, rig.pid) = rig.open(&["new-window", "-d", "-t", "m67:"], &script);
        rig.birth = process_birth_identity(rig.pid).unwrap();
        rig.start = started(&rig.birth);
        rig.tmux(&["set-option", "-p", "-t", &rig.pane, "@team_agent_pane_binding_nonce", NONCE]);
        until("the worker's pane", || rig.root.join("box/ready").exists());
        if provider == "pi" {
            until("the wrapper's running receipt", || {
                let status = "#{@team-agent-provider-exit-status}";
                rig.tmux(&["display-message", "-p", "-t", &rig.pane, status]) == "running"
            });
        }
        assert_eq!(process_birth_identity(rig.pid).unwrap(), rig.birth, "fixture: one pane process");
        rig
    }

    fn path(&self) -> String {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(self.root.join("bin")).chain(std::env::split_paths(&path));
        std::env::join_paths(dirs).unwrap().into_string().unwrap()
    }

    fn plain_script(&self) -> String {
        format!(
            "PATH='{}' exec '{}' '{}' '{}' plain",
            self.path(),
            on_path("python3").display(),
            self.root.join("driver.py").display(),
            self.root.join("box").display()
        )
    }

    /// A real Pi is a node script that titles itself "pi", run under the production worker wrapper.
    fn pi_script(&self) -> String {
        let pi = self.root.join("bin/pi");
        let body = format!(
            "#!{}\nprocess.title = 'pi';\nconst {{ status }} = require('node:child_process')\
             .spawnSync({:?}, [{:?}, {:?}, 'pi'], {{ stdio: 'inherit' }});\nprocess.exit(status ?? 1);\n",
            on_path("node").display(),
            on_path("python3"),
            self.root.join("driver.py"),
            self.root.join("box"),
        );
        std::fs::write(&pi, body).unwrap();
        std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
        let argv = [
            "pi", "-e", "team-agent.ts", "--append-system-prompt", "You are a worker.", "--session-dir", "sessions",
            "--session-id", SESSION, "--name", SEAT,
        ]
        .map(str::to_owned);
        let env = BTreeMap::from([("PATH".to_owned(), self.path())]);
        team_agent::tmux_backend::worker_shell_wrapper_command(&argv, &self.ws, &env, &[], "pi")
    }

    fn tmux(&self, args: &[&str]) -> String {
        let mut command = Command::new("tmux");
        command.env_clear().env("HOME", self.env.home()).env("SHELL", "/bin/sh");
        for key in ["PATH", "TMPDIR", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let out = command.args(["-f", "/dev/null", "-S", &self.socket]).args(args).output().unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn open(&self, how: &[&str], script: &str) -> (String, u32) {
        let print = ["-P", "-F", "#{pane_id} #{pane_pid}", "sh", "-lc", script];
        let out = self.tmux(&[how, &print].concat());
        let (pane, pid) = out.split_once(' ').unwrap();
        (pane.to_owned(), pid.parse().unwrap())
    }

    // ---- Records ----

    /// A record time this many milliseconds before the worker's process started.
    fn before(&self, millis: i64) -> Value {
        let at = self.start - TimeDelta::milliseconds(millis);
        at.to_rfc3339_opts(SecondsFormat::Micros, true).into()
    }

    /// The seat's own row. Its birth identifies it, however old its spawn time is.
    fn seat_row(&self) -> Value {
        json!({
            "agent_id": SEAT, "owner_team_id": TEAM, "provider": self.provider, "status": "running",
            "pane_id": self.pane, "pane_pid": self.pid, "pane_birth_identity": self.birth,
            "binding_nonce": NONCE, "spawn_epoch": 3, "spawned_at": self.before(LONG_AGO),
            "session_id": SESSION, "spawn_cwd": self.ws,
        })
    }

    /// Another team holding the given parts.
    fn team(&self, parts: Value) -> Value {
        let mut team = json!({"status": "alive", "workspace": self.ws, "tmux_socket": self.socket, "agents": {}});
        for (key, value) in parts.as_object().unwrap() {
            team[key] = value.clone();
        }
        team
    }

    /// Another team's worker row that has this process's number and no birth.
    fn worker(&self, fields: Value) -> Value {
        let mut row = json!({"agent_id": "former", "provider": self.provider, "pane_pid": self.pid});
        for (key, value) in fields.as_object().unwrap() {
            row[key] = value.clone();
        }
        self.team(json!({"agents": {"former": row}}))
    }

    /// The shape found in the field: stopped on request, with neither a pane nor a birth.
    fn stopped(&self, spawned_at: Value) -> Value {
        self.worker(json!({"status": "stopped", "explicit_stop": true, "spawned_at": spawned_at}))
    }

    /// A leader record that has this process's number and no birth.
    fn lease(&self, pane: &str, fields: Value) -> Value {
        let mut row = json!({
            "status": "attached", "mode": "direct_tmux", "provider": self.provider, "tmux_socket": self.socket,
            "pane_id": pane, "pane_pid": self.pid, "leader_session_uuid": "old-leader", "owner_epoch": 1,
        });
        for (key, value) in fields.as_object().unwrap() {
            row[key] = value.clone();
        }
        row
    }

    fn attached(&self, pane: &str, fields: Value) -> Value {
        self.team(json!({"leader_receiver": self.lease(pane, fields)}))
    }

    /// The live team, with or without its seat. Teams are written in key order, so "a-" is read before it.
    fn publish(&self, seat: Option<Value>, others: &[(&str, Value)]) {
        let mut agents = json!({"peer": {"owner_team_id": TEAM, "status": "running"}});
        if let Some(row) = seat {
            agents[SEAT] = row;
        }
        let live = json!({
            "team_id": TEAM, "team_key": TEAM, "status": "running", "workspace": self.ws,
            "tmux_socket": self.socket, "session_name": "m67", "agents": agents,
            "leader_receiver": {"mode": "direct_tmux", "status": "attached",
                "pane_id": self.leader.0, "pane_pid": self.leader.1},
        });
        let sorted: BTreeMap<_, _> = others.iter().cloned().chain([(TEAM, live)]).collect();
        let mut teams = json!({});
        for (key, team) in sorted {
            teams[key] = team;
        }
        let state = json!({"active_team_key": TEAM, "teams": teams});
        std::fs::write(self.ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.ws.join(".team/runtime/state.json")).unwrap()).unwrap()
    }

    // ---- Calls from the worker's process ----

    fn submit(&self, argv: Value, stdin: String) -> PathBuf {
        let dir = self.root.join("box");
        let n = (0..).find(|n| !dir.join(format!("{n}.job")).exists()).unwrap();
        let job = json!({"argv": argv, "stdin": stdin, "cwd": self.ws});
        std::fs::write(dir.join("next"), job.to_string()).unwrap();
        std::fs::rename(dir.join("next"), dir.join(format!("{n}.job"))).unwrap();
        dir.join(format!("{n}.done"))
    }

    fn result(done: &Path) -> Value {
        until("the caller's command", || done.exists());
        serde_json::from_slice(&std::fs::read(done).unwrap()).unwrap()
    }

    /// One message to the leader through a new tool server.
    fn tool(&self, text: &str) -> (bool, Value) {
        let argv = json!(["team-agent", "mcp-server", "--workspace", self.ws]);
        let done = Self::result(&self.submit(argv, tell_leader(1, text)));
        assert_eq!(done["code"], 0, "fixture: tool server: {done}");
        answer(done["stdout"].as_str().unwrap().trim())
    }

    /// One message through the command line.
    fn cli(&self, to: &str, text: &str, team: &[&str]) -> Value {
        let send = ["team-agent", "send", to, text, "--mailbox", "--json"];
        Self::result(&self.submit(json!([&send, team].concat()), String::new()))
    }

    /// A text no earlier message of this rig used.
    fn text(&self) -> String {
        self.sent.set(self.sent.get() + 1);
        format!("m67-text-{}-end", self.sent.get())
    }

    /// The senders of the messages with this text that a member of the team was left.
    fn senders(&self, team: &str, to: &str, text: &str) -> Vec<String> {
        self.stored(team, to)
            .iter()
            .filter(|m| m["content"].as_str().unwrap().contains(text))
            .map(|m| m["sender"].as_str().unwrap().to_owned())
            .collect()
    }

    fn stored(&self, team: &str, to: &str) -> Vec<Value> {
        if !self.ws.join(".team/inbox").exists() {
            return Vec::new();
        }
        let inbox = team_agent::inbox_store::read(&self.ws, to, 64, Some(team)).unwrap();
        inbox["messages"].as_array().unwrap().clone()
    }

    // ---- What the caller must see ----

    /// Both ways of sending reach the seat's own leader once, signed by the seat.
    fn assert_served(&self, others: &[(&str, Value)], why: &str) {
        let (tool, cli) = (self.text(), self.text());
        let (ok, body) = self.tool(&tool);
        assert!(ok, "{why}: the tool was refused: {body}");
        let sent = self.cli("leader", &cli, &[]);
        assert_eq!(sent["code"], 0, "{why}: the command was refused: {sent}");
        for text in [&tool, &cli] {
            assert_eq!(self.senders(TEAM, "leader", text), [SEAT], "{why}: {text}");
        }
        self.assert_untouched(others, why);
    }

    fn assert_untouched(&self, others: &[(&str, Value)], why: &str) {
        let state = self.state();
        for (key, team) in others {
            assert_eq!(self.stored(key, "leader"), Vec::<Value>::new(), "{why}: {key} got a message");
            for part in ["status", "agents", "leader_receiver", "team_owner", "leader_client"] {
                assert_eq!(state["teams"][key][part], team[part], "{why}: {part} of {key} must stay as it was");
            }
        }
    }

    /// Both ways of sending are refused as a conflict. Nothing is stored and no record changes.
    fn assert_conflict(&self, why: &str) {
        // Read before the conflicting record, a Pi seat is bound to its Pi, and that write normalizes the live team.
        let records = || {
            let mut teams = self.state()["teams"].take();
            let live = teams[TEAM]["agents"].take();
            teams[TEAM] = live;
            teams[TEAM][SEAT].as_object_mut().unwrap().remove("pi_occupant");
            teams
        };
        let before = records();
        let (tool, cli) = (self.text(), self.text());
        let (ok, body) = self.tool(&tool);
        assert!(!ok, "{why}: the tool must be refused: {body}");
        assert_eq!(body["reason"], "mcp.scope_refused", "{why}: {body}");
        assert_eq!(body["expected_agent_id"], "<missing>", "{why}: {body}");
        assert_eq!(body["hint"], CONFLICT, "{why}: {body}");
        let sent = self.cli("leader", &cli, &[]);
        assert_eq!(sent["code"], 2, "{why}: the command must be refused: {sent}");
        assert!(sent.to_string().contains("invalid_caller_tuple"), "{why}: {sent}");
        for text in [&tool, &cli] {
            assert_eq!(self.senders(TEAM, "leader", text), Vec::<String>::new(), "{why}: {text}");
        }
        assert_eq!(records(), before, "{why}: a refusal must not change a record");
    }

    /// The seat works alone, and still works with the record read before or after its own team.
    fn passes_over(&self, record: &Value, why: &str) {
        self.publish(Some(self.seat_row()), &[]);
        self.assert_served(&[], "fixture: the seat alone");
        for key in ["a-old", "z-old"] {
            let others = [(key, record.clone())];
            self.publish(Some(self.seat_row()), &others);
            self.assert_served(&others, &format!("{why} ({key})"));
        }
    }

    /// The seat works alone, and is refused with the record read before or after its own team.
    fn conflicts_with(&self, record: &Value, why: &str) {
        self.publish(Some(self.seat_row()), &[]);
        self.assert_served(&[], "fixture: the seat alone");
        for key in ["a-old", "z-old"] {
            self.publish(Some(self.seat_row()), &[(key, record.clone())]);
            self.assert_conflict(&format!("{why} ({key})"));
        }
    }

    /// Who signs a message the seat sends to a member of the old team.
    fn signature_in(&self, mut old: Value) -> Vec<String> {
        old["agents"] = json!({"helper": {"agent_id": "helper", "provider": "claude", "status": "stopped"}});
        self.publish(Some(self.seat_row()), &[("old", old)]);
        let text = self.text();
        let sent = self.cli("helper", &text, &["--team", "old"]);
        assert_eq!(sent["code"], 0, "a named send is not refused: {sent}");
        self.senders("old", "helper", &text)
    }

    fn member_address(&self) -> String {
        format!("{}::{TEAM}/{SEAT}", self.ws.display())
    }
}

// ---- Worker records whose number was reused ----

#[test]
#[serial_test::serial(env)]
fn r_a_stopped_worker_without_a_pane_is_passed_over() {
    let rig = Rig::new();
    rig.passes_over(&rig.stopped(rig.before(LONG_AGO)), "stopped, no pane");
}

#[test]
#[serial_test::serial(env)]
fn r_a_stopped_worker_that_kept_its_pane_is_passed_over() {
    let rig = Rig::new();
    let old = rig.worker(json!({"status": "stopped", "pane_id": OLD_PANE, "spawned_at": rig.before(LONG_AGO)}));
    rig.passes_over(&old, "stopped, another pane");
}

#[test]
#[serial_test::serial(env)]
fn r_a_worker_still_marked_running_is_passed_over() {
    let rig = Rig::new();
    let old = rig.worker(json!({"status": "running", "pane_id": OLD_PANE, "spawned_at": rig.before(LONG_AGO)}));
    rig.passes_over(&old, "running, another pane");
}

#[test]
#[serial_test::serial(env)]
fn r_a_running_worker_without_a_pane_is_passed_over() {
    let rig = Rig::new();
    let old = rig.worker(json!({"status": "running", "spawned_at": rig.before(LONG_AGO)}));
    rig.passes_over(&old, "running, no pane");
}

/// The pane number was reused as well, so the old row names this very pane.
#[test]
#[serial_test::serial(env)]
fn r_a_running_worker_on_the_same_pane_number_is_passed_over() {
    let rig = Rig::new();
    let old = rig.worker(json!({"status": "running", "pane_id": rig.pane, "spawned_at": rig.before(LONG_AGO)}));
    rig.passes_over(&old, "running, this pane");
}

/// The host has restarted since, whatever its uptime.
#[test]
#[serial_test::serial(env)]
fn r_a_worker_recorded_before_the_host_restarted_is_passed_over() {
    let rig = Rig::new();
    rig.passes_over(&rig.stopped("2020-01-01T00:00:00Z".into()), "an earlier boot");
}

#[test]
#[serial_test::serial(env)]
fn r_a_worker_recorded_just_over_the_limit_is_passed_over() {
    let rig = Rig::new();
    rig.passes_over(&rig.stopped(rig.before(120_001 + SLACK)), "just over 120 s");
}

// ---- Leader records whose number was reused ----

#[test]
#[serial_test::serial(env)]
fn r_an_attached_leader_is_dated_by_its_attachment() {
    let rig = Rig::new();
    let old = rig.attached(OLD_PANE, json!({"attached_at": rig.before(LONG_AGO)}));
    rig.passes_over(&old, "attached_at only");
}

#[test]
#[serial_test::serial(env)]
fn r_an_attached_leader_without_an_attachment_time_is_dated_by_its_claim() {
    let rig = Rig::new();
    let old = rig.attached(OLD_PANE, json!({"claimed_at": rig.before(LONG_AGO)}));
    rig.passes_over(&old, "claimed_at only");
}

#[test]
#[serial_test::serial(env)]
fn r_an_attached_leader_with_a_spawn_time_is_dated_by_it() {
    let rig = Rig::new();
    let times = json!({"spawned_at": rig.before(LONG_AGO), "attached_at": rig.before(0)});
    rig.passes_over(&rig.attached(OLD_PANE, times), "an old spawned_at");
}

#[test]
#[serial_test::serial(env)]
fn r_the_retained_owner_of_a_stopped_team_is_passed_over() {
    let rig = Rig::new();
    let owner = rig.lease(OLD_PANE, json!({"claimed_at": rig.before(LONG_AGO)}));
    let old = rig.team(json!({"status": "shutdown", "leader_receiver": null, "team_owner": owner}));
    rig.passes_over(&old, "retained owner");
}

/// The product writes no time on this record; the date here only shows that the same rule reaches it.
#[test]
#[serial_test::serial(env)]
fn r_a_dated_leader_client_is_passed_over() {
    let rig = Rig::new();
    let client = rig.lease(OLD_PANE, json!({"attached_at": rig.before(LONG_AGO)}));
    rig.passes_over(&rig.team(json!({"leader_client": client})), "leader client");
}

// ---- Several records, or no seat ----

#[test]
#[serial_test::serial(env)]
fn r_several_reused_records_are_passed_over_together() {
    let rig = Rig::new();
    let others = [
        ("a-stopped", rig.stopped(rig.before(LONG_AGO))),
        ("b-leader", rig.attached(OLD_PANE, json!({"attached_at": rig.before(LONG_AGO)}))),
        ("y-running", rig.worker(json!({"status": "running", "pane_id": rig.pane, "spawned_at": rig.before(LONG_AGO)}))),
        ("z-stopped", rig.stopped(rig.before(LONG_AGO))),
    ];
    rig.publish(Some(rig.seat_row()), &others);
    rig.assert_served(&others, "four old records");
}

/// Passing a record over gives its identity to nobody.
#[test]
#[serial_test::serial(env)]
fn r_a_reused_record_alone_leaves_the_caller_without_a_record() {
    let rig = Rig::new();
    rig.publish(None, &[("old", rig.stopped(rig.before(LONG_AGO)))]);
    let (ok, body) = rig.tool(&rig.text());
    assert!(!ok && body["hint"] == NO_RECORD, "no record is not a conflict: {body}");
    let text = rig.text();
    let sent = rig.cli("leader", &text, &["--team", TEAM]);
    assert_eq!(sent["code"], 0, "a named send is not refused: {sent}");
    assert_eq!(rig.senders(TEAM, "leader", &text), ["operator"]);
}

/// A reused record beside a real conflict must not hide it.
#[test]
#[serial_test::serial(env)]
fn g_a_reused_record_does_not_hide_a_real_conflict() {
    let rig = Rig::new();
    let clash = rig.stopped(rig.before(1_000));
    let others = [("a-old", rig.stopped(rig.before(LONG_AGO))), ("z-clash", clash)];
    rig.publish(Some(rig.seat_row()), &others);
    rig.assert_conflict("a current record behind an old one");
}

// ---- Signing for a team whose leader record was reused ----

#[test]
#[serial_test::serial(env)]
fn r_a_reused_leader_record_does_not_sign_for_its_team() {
    let rig = Rig::new();
    let old = rig.attached(&rig.pane, json!({"attached_at": rig.before(LONG_AGO)}));
    assert_eq!(rig.signature_in(old), [rig.member_address()], "the seat signs as itself");
}

#[test]
#[serial_test::serial(env)]
fn r_a_reused_retained_owner_does_not_sign_for_its_team() {
    let rig = Rig::new();
    let owner = rig.lease(&rig.pane, json!({"claimed_at": rig.before(LONG_AGO)}));
    let old = rig.team(json!({"status": "shutdown", "leader_receiver": null, "team_owner": owner}));
    assert_eq!(rig.signature_in(old), [rig.member_address()], "the seat signs as itself");
}

/// Without a birth, a leader record of this lifetime still proves the leader.
#[test]
#[serial_test::serial(env)]
fn g_a_current_leader_record_without_a_birth_still_signs_for_its_team() {
    let rig = Rig::new();
    let current = rig.attached(&rig.pane, json!({"attached_at": rig.before(-1_000)}));
    assert_eq!(rig.signature_in(current), ["leader"], "attached");
    let owner = rig.lease(&rig.pane, json!({"claimed_at": rig.before(-1_000)}));
    let retained = rig.team(json!({"status": "shutdown", "leader_receiver": null, "team_owner": owner}));
    assert_eq!(rig.signature_in(retained), ["leader"], "retained");
}

// ---- Pi records on this pane number, which are first tried for a rebind ----

fn old_pi_worker(rig: &Rig, spawned_at: Value) -> Value {
    rig.worker(json!({"status": "running", "pane_id": rig.pane, "session_id": OTHER_SESSION, "spawned_at": spawned_at}))
}

fn old_pi_leader(rig: &Rig, attached_at: Value) -> Value {
    rig.attached(&rig.pane, json!({"session_id": OTHER_SESSION, "attached_at": attached_at}))
}

#[test]
#[serial_test::serial(env)]
fn r_a_reused_pi_worker_that_cannot_be_rebound_is_passed_over() {
    let rig = Rig::with("pi");
    rig.passes_over(&old_pi_worker(&rig, rig.before(LONG_AGO)), "Pi worker");
}

#[test]
#[serial_test::serial(env)]
fn r_a_reused_pi_leader_that_cannot_be_rebound_is_passed_over() {
    let rig = Rig::with("pi");
    rig.passes_over(&old_pi_leader(&rig, rig.before(LONG_AGO)), "Pi leader");
}

#[test]
#[serial_test::serial(env)]
fn g_a_current_pi_record_that_cannot_be_rebound_stays_a_conflict() {
    let rig = Rig::with("pi");
    rig.conflicts_with(&old_pi_worker(&rig, rig.before(1_000)), "Pi worker");
    rig.conflicts_with(&old_pi_leader(&rig, rig.before(-1_000)), "Pi leader");
}

// ---- Records that cannot be proved old stay conflicts ----

#[test]
#[serial_test::serial(env)]
fn g_a_stopped_worker_of_this_lifetime_stays_a_conflict() {
    let rig = Rig::new();
    rig.conflicts_with(&rig.stopped(rig.before(1_000)), "stopped, no pane, just spawned");
    let same_pane = rig.worker(json!({"status": "stopped", "pane_id": rig.pane, "spawned_at": rig.before(1_000)}));
    rig.conflicts_with(&same_pane, "stopped, this pane, just spawned");
}

#[test]
#[serial_test::serial(env)]
fn g_a_process_older_than_the_record_stays_a_conflict() {
    let rig = Rig::new();
    rig.conflicts_with(&rig.stopped(rig.before(-3_600_000)), "recorded an hour after the process started");
}

#[test]
#[serial_test::serial(env)]
fn g_a_worker_recorded_at_the_limit_or_inside_it_stays_a_conflict() {
    let rig = Rig::new();
    rig.conflicts_with(&rig.stopped(rig.before(120_000 - SLACK)), "exactly 120 s");
    rig.conflicts_with(&rig.stopped(rig.before(100_000)), "100 s");
}

#[test]
#[serial_test::serial(env)]
fn g_a_leader_recorded_at_the_limit_or_inside_it_stays_a_conflict() {
    let rig = Rig::new();
    let at = rig.before(120_000 - SLACK);
    rig.conflicts_with(&rig.attached(OLD_PANE, json!({"attached_at": at})), "attached, exactly 120 s");
    let owner = rig.lease(OLD_PANE, json!({"claimed_at": at}));
    let retained = rig.team(json!({"status": "shutdown", "leader_receiver": null, "team_owner": owner}));
    rig.conflicts_with(&retained, "retained owner, exactly 120 s");
}

/// A later field must not overrule the one that dates the record.
#[test]
#[serial_test::serial(env)]
fn g_only_the_first_time_a_leader_record_has_is_used() {
    let rig = Rig::new();
    let spawned = json!({"spawned_at": rig.before(1_000), "attached_at": rig.before(LONG_AGO)});
    rig.conflicts_with(&rig.attached(OLD_PANE, spawned), "a current spawned_at");
    let attached = json!({"attached_at": rig.before(-1_000), "claimed_at": rig.before(LONG_AGO)});
    rig.conflicts_with(&rig.attached(OLD_PANE, attached), "a current attached_at");
}

#[test]
#[serial_test::serial(env)]
fn g_a_worker_without_a_readable_time_stays_a_conflict() {
    let rig = Rig::new();
    let undated = rig.worker(json!({"status": "stopped", "explicit_stop": true}));
    rig.conflicts_with(&undated, "no spawned_at");
    rig.conflicts_with(&rig.stopped("long ago".into()), "an unreadable spawned_at");
}

#[test]
#[serial_test::serial(env)]
fn g_a_leader_without_a_time_stays_a_conflict() {
    let rig = Rig::new();
    rig.conflicts_with(&rig.attached(OLD_PANE, json!({})), "attached");
    let client = rig.lease(OLD_PANE, json!({}));
    rig.conflicts_with(&rig.team(json!({"leader_client": client})), "leader client");
}

/// A null birth says the capture failed; time does not stand in for it.
#[test]
#[serial_test::serial(env)]
fn g_a_null_birth_stays_a_conflict_however_old_the_record_is() {
    let rig = Rig::new();
    let mut worker = rig.stopped(rig.before(LONG_AGO));
    worker["agents"]["former"]["pane_birth_identity"] = Value::Null;
    rig.conflicts_with(&worker, "worker");
    let times = json!({"attached_at": rig.before(LONG_AGO), "pane_birth_identity": null});
    rig.conflicts_with(&rig.attached(OLD_PANE, times), "leader");
}

/// A matching birth names this process, so the record's age proves nothing.
#[test]
#[serial_test::serial(env)]
fn g_a_matching_birth_outweighs_an_old_time() {
    let rig = Rig::new();
    for status in ["running", "stopped"] {
        let claim = rig.worker(json!({"status": status, "pane_id": rig.pane, "pane_birth_identity": rig.birth,
            "binding_nonce": NONCE, "spawned_at": rig.before(LONG_AGO)}));
        rig.conflicts_with(&claim, &format!("two claims on one process, the other {status}"));
    }
}

/// An upgrade must not cost a live seat from before births were stamped its identity.
#[test]
#[serial_test::serial(env)]
fn g_a_live_seat_without_a_birth_keeps_its_identity() {
    let rig = Rig::new();
    let mut row = rig.seat_row();
    row.as_object_mut().unwrap().remove("pane_birth_identity");
    for (millis, why) in [(1_000, "just spawned"), (120_000 - SLACK, "at the limit")] {
        row["spawned_at"] = rig.before(millis);
        rig.publish(Some(row.clone()), &[]);
        rig.assert_served(&[], why);
    }
}

// ---- A tool server that started without an identity ----

#[test]
#[serial_test::serial(env)]
fn r_a_refused_server_works_once_the_conflict_is_gone() {
    let rig = Rig::new();
    rig.publish(Some(rig.seat_row()), &[("old", rig.stopped(rig.before(1_000)))]);
    let script = r#"{ printf '%s' "$1"; until [ -e go ]; do sleep 0.05; done; printf '%s' "$2"; } | team-agent mcp-server --workspace "$PWD" > replies"#;
    let texts = [rig.text(), rig.text()];
    let argv = json!(["sh", "-c", script, "sh", tell_leader(1, &texts[0]), tell_leader(2, &texts[1])]);
    let running = rig.submit(argv, String::new());
    let read = || std::fs::read_to_string(rig.ws.join("replies")).unwrap_or_default();
    until("the first refusal", || read().ends_with('\n'));
    assert_eq!(rig.stored(TEAM, "leader"), Vec::<Value>::new(), "nothing was stored");
    rig.publish(Some(rig.seat_row()), &[]);
    std::fs::write(rig.ws.join("go"), "").unwrap();
    assert_eq!(Rig::result(&running)["code"], 0, "fixture: tool server");
    let replies = read();
    let replies: Vec<_> = replies.lines().map(answer).collect();
    assert_eq!(replies.len(), 2, "fixture: one answer per call: {replies:?}");
    assert!(!replies[0].0 && replies[0].1["hint"] == CONFLICT, "the first call: {}", replies[0].1);
    assert!(replies[1].0, "the second call, on the corrected state: {}", replies[1].1);
    assert_eq!(rig.senders(TEAM, "leader", &texts[0]), Vec::<String>::new(), "a refused message is not stored");
    assert_eq!(rig.senders(TEAM, "leader", &texts[1]), [SEAT], "the second is stored once, from the seat");
    rig.assert_served(&[], "a new server on the corrected state");
}
