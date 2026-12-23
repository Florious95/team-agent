//! M46: replacing the PATH binary under a running Pi member must not cost the member its tools.
//!
//! A df823b64 `mcp-server` captured its binding at start and hands that receipt to whatever
//! `team-agent mcp-tool-once` PATH holds at each call. The seat row it was captured from has no
//! `pi_occupant`. The new worker must prove the original Pi from the live terminal, record it and
//! serve the call; whatever it cannot prove stays "member binding changed" and writes nothing.
//!
//! The Pi panes use the production worker wrapper. The resident server is a process with a real
//! server's argv that hands over a receipt in the df823b64 format, run beneath the Pi (or, where a
//! test says so, beneath the pane's shell only).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/direct_fixture.rs"]
mod direct_fixture;

use std::collections::BTreeMap;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use team_agent_contract::host::process::process_birth_identity;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TEAM: &str = "alpha";
const SEAT: &str = "worker-a";
const SESSION: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-0000000000b2";
const NONCE: &str = "m46-live-nonce";
const REFUSAL: &str = "member binding changed";
const MARKER: &str = "m46 hot upgrade witness";
const TOOLS: [&str; 3] = ["get_team_status", "send_message", "report_result"];

/// Runs commands on request beneath its own parent. argv: box directory, "pi" or "shell".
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
    done = subprocess.run(spec['argv'], input=spec['stdin'].encode(), capture_output=True,
                          env={**os.environ, **spec['env']}, cwd=spec['cwd'])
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

/// Where a call comes from: beneath the seat's Pi, or beneath its pane shell but not the Pi.
#[derive(Clone, Copy, Debug)]
enum Caller {
    Pi,
    Shell,
}

struct Seat {
    label: String,
    pane: String,
    /// The pane's own process: the wrapper shell.
    root: u32,
    pi: u32,
}

struct Rig {
    root: PathBuf,
    ws: PathBuf,
    socket: String,
    leader: (String, u32),
}

impl Rig {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "m46-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let ws = root.join("ws");
        for dir in [
            ws.join(".team/runtime"),
            root.join("home"),
            root.join("bin"),
            root.join("old"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let driver = DRIVER.replace("@EDITOR@", direct_fixture::PI_EDITOR);
        std::fs::write(root.join("driver.py"), driver).unwrap();
        // A real Pi is a node script that titles itself "pi".
        let pi = root.join("bin/pi");
        std::fs::write(
            &pi,
            format!(
                "#!{}\nprocess.title = 'pi';\nconst {{ status }} = require('node:child_process')\
             .spawnSync({:?}, [{:?}, process.env.M46_BOX, 'pi'], {{ stdio: 'inherit' }});\n\
             process.exit(status ?? 1);\n",
                on_path("node").display(),
                on_path("python3"),
                root.join("driver.py")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("/bin/bash", root.join("old/team-agent")).unwrap();
        let mut rig = Self {
            socket: root.join("t.sock").to_str().unwrap().to_owned(),
            leader: (String::new(), 0),
            root,
            ws,
        };
        rig.leader = rig.pane(true, "leader", "exec tail -f /dev/null");
        rig
    }

    fn tmux(&self, args: &[&str]) -> String {
        let mut command = Command::new("tmux");
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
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
        assert!(
            out.status.success(),
            "fixture: tmux {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn pane(&self, first: bool, name: &str, script: &str) -> (String, u32) {
        let mut args = if first {
            vec!["new-session", "-d", "-s", "m46", "-x", "120", "-y", "40"]
        } else {
            vec!["new-window", "-d", "-t", "m46:"]
        };
        args.extend([
            "-n",
            name,
            "-P",
            "-F",
            "#{pane_id} #{pane_pid}",
            "sh",
            "-lc",
            script,
        ]);
        let out = self.tmux(&args);
        let (pane, pid) = out.split_once(' ').unwrap();
        (pane.to_owned(), pid.parse().unwrap())
    }

    /// A live Pi worker pane, launched for `session` the way Team Agent launches one.
    fn pi(&self, label: &str, session: &str) -> Seat {
        let boxes = [Caller::Pi, Caller::Shell].map(|from| self.mailbox(label, from));
        for dir in &boxes {
            std::fs::create_dir_all(dir).unwrap();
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
            session,
            "--name",
            SEAT,
        ]
        .map(str::to_owned);
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap()
        .into_string()
        .unwrap();
        let env = BTreeMap::from([
            ("PATH".to_owned(), path),
            ("M46_BOX".to_owned(), boxes[0].to_str().unwrap().to_owned()),
        ]);
        let wrapper = team_agent::tmux_backend::worker_shell_wrapper_command(
            &argv,
            &self.ws,
            &env,
            &[],
            "pi",
        );
        let script = format!(
            "'{}' '{}' '{}' shell & {wrapper}",
            on_path("python3").display(),
            self.root.join("driver.py").display(),
            boxes[1].display()
        );
        let (pane, root) = self.pane(false, label, &script);
        self.tmux(&[
            "set-option",
            "-p",
            "-t",
            &pane,
            "@team_agent_pane_binding_nonce",
            NONCE,
        ]);
        until("the Pi pane", || {
            boxes.iter().all(|dir| dir.join("ready").exists())
        });
        until("the wrapper's running receipt", || {
            self.tmux(&[
                "display-message",
                "-p",
                "-t",
                &pane,
                "#{@team-agent-provider-exit-status}",
            ]) == "running"
        });
        let pi = std::fs::read_to_string(boxes[0].join("ready"))
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(pi, root, "fixture: the Pi is a child of the pane shell");
        Seat {
            label: label.to_owned(),
            pane,
            root,
            pi,
        }
    }

    fn mailbox(&self, label: &str, from: Caller) -> PathBuf {
        self.root.join(format!("{label}-{from:?}"))
    }

    /// The seat row df823b64 published at launch: complete, but without `pi_occupant`.
    fn legacy_row(&self, seat: &Seat) -> Value {
        json!({
            "agent_id": SEAT, "owner_team_id": TEAM, "provider": "pi", "status": "running",
            "window": seat.label, "pane_id": seat.pane, "pane_pid": seat.root,
            "pane_birth_identity": process_birth_identity(seat.root).unwrap(),
            "binding_nonce": NONCE, "spawn_epoch": 3, "spawned_at": "2026-12-20T00:00:00+00:00",
            "pi_editor_generation": "m46-editor-1", "session_id": SESSION, "spawn_cwd": self.ws,
        })
    }

    fn publish(&self, row: &Value) {
        let state = json!({
            "active_team_key": TEAM, "tmux_socket": self.socket, "session_name": "m46",
            "teams": {TEAM: {
                "team_id": TEAM, "team_key": TEAM, "status": "running", "workspace": self.ws,
                "tmux_socket": self.socket, "session_name": "m46",
                "agents": {SEAT: row, "peer-c": {"owner_team_id": TEAM, "status": "running"}},
                "leader_receiver": {"mode": "direct_tmux", "status": "attached", "window_name": "leader",
                    "pane_id": self.leader.0, "pane_pid": self.leader.1},
            }},
        });
        std::fs::write(
            self.ws.join(".team/runtime/state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.ws.join(".team/runtime/state.json")).unwrap())
            .unwrap()
    }

    fn row(&self) -> Value {
        self.state()["teams"][TEAM]["agents"][SEAT].clone()
    }

    /// The binding a df823b64 server captured from `row` and has held ever since.
    fn receipt(&self, row: &Value) -> Value {
        json!({"team": TEAM, "agent": SEAT, "session": null, "generation": [
            self.socket, row["pane_id"], null, row["binding_nonce"], row["provider"], row["pane_pid"],
            row["pane_birth_identity"], row["spawn_epoch"], row["spawned_at"], null,
            row["pi_editor_generation"], null
        ]})
    }

    fn run(&self, seat: &Seat, from: Caller, argv: Value, stdin: String, env: Value) -> Value {
        let dir = self.mailbox(&seat.label, from);
        let n = (0..)
            .find(|n| !dir.join(format!("{n}.job")).exists())
            .unwrap();
        let job = json!({"argv": argv, "stdin": stdin, "env": env, "cwd": self.ws});
        std::fs::write(dir.join("next"), job.to_string()).unwrap();
        std::fs::rename(dir.join("next"), dir.join(format!("{n}.job"))).unwrap();
        let done = dir.join(format!("{n}.done"));
        until("the caller's command", || done.exists());
        serde_json::from_slice(&std::fs::read(done).unwrap()).unwrap()
    }

    /// One tools/call: the resident old server starts the new worker and hands it the receipt.
    fn call(
        &self,
        seat: &Seat,
        from: Caller,
        receipt: &Value,
        tool: &str,
        mut env: Value,
    ) -> Value {
        let arguments = match tool {
            "send_message" => json!({"to": "peer-c", "content": MARKER, "mailbox": true}),
            "report_result" => json!({"status": "success", "summary": MARKER,
                "presentation": {"sink": "casefile", "class": "message", "case_id": "m46"}}),
            _ => json!({}),
        };
        let request = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}});
        env["M46_NEW"] = json!(BIN);
        env["M46_WS"] = json!(self.ws);
        let script = r#""$M46_NEW" mcp-tool-once --workspace "$M46_WS"; exit $?"#;
        let argv = json!([
            self.root.join("old/team-agent"),
            "-c",
            script,
            "mcp-server",
            "--workspace",
            self.ws
        ]);
        let done = self.run(seat, from, argv, format!("\0{receipt}\n{request}\n"), env);
        let frame: Value = serde_json::from_str(done["stdout"].as_str().unwrap())
            .unwrap_or_else(|_| panic!("{tool}: the worker must answer with one frame: {done}"));
        assert_eq!(frame["id"], json!(7), "{tool}: {frame}");
        frame
    }

    fn inbox(&self, recipient: &str) -> Vec<Value> {
        if !self.ws.join(".team/inbox").exists() {
            return Vec::new();
        }
        team_agent::inbox_store::read(&self.ws, recipient, 64, Some(TEAM)).unwrap()["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn assert_migrated(&self, seat: &Seat, before: &Value) {
        let after = self.row();
        let occupant = &after["pi_occupant"];
        assert_eq!(
            (&occupant["pid"], &occupant["session"], &occupant["pane"]),
            (&json!(seat.pi), &json!(SESSION), &json!(seat.pane)),
            "the original seat records its own live Pi: {after}"
        );
        for (key, value) in before.as_object().unwrap() {
            assert_eq!(
                &after[key], value,
                "migration must not change {key}: {after}"
            );
        }
    }

    /// Every tool refuses the caller, stores nothing and leaves the runtime state as it was.
    fn assert_refused(&self, seat: &Seat, from: Caller, receipt: &Value, env: Value, why: &str) {
        let before = self.state();
        for tool in TOOLS {
            let frame = self.call(seat, from, receipt, tool, env.clone());
            assert!(
                frame["result"]["isError"] != json!(false) && frame.to_string().contains(REFUSAL),
                "{why}: {tool} must be refused with '{REFUSAL}': {frame}"
            );
            assert_eq!(
                self.state(),
                before,
                "{why}: a refused {tool} must not write runtime state"
            );
        }
        for recipient in ["peer-c", "leader"] {
            assert_eq!(
                self.inbox(recipient),
                Vec::<Value>::new(),
                "{why}: nothing is stored for {recipient}"
            );
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The first tool migrates the row; the same old receipt then serves the others.
fn old_server_is_served(tools: [&str; 3]) {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let row = rig.legacy_row(&seat);
    let receipt = rig.receipt(&row);
    rig.publish(&row);
    for tool in tools {
        let frame = rig.call(&seat, Caller::Pi, &receipt, tool, json!({}));
        assert!(
            frame.get("error").is_none() && frame["result"]["isError"] == json!(false),
            "{tool} from the server that was already running must succeed: {frame}"
        );
        rig.assert_migrated(&seat, &row);
        let recipient = match tool {
            "send_message" => "peer-c",
            "report_result" => "leader",
            _ => {
                assert!(
                    frame.to_string().contains(SEAT),
                    "the status is the seat's own team: {frame}"
                );
                continue;
            }
        };
        let stored = rig.inbox(recipient);
        assert!(
            stored.len() == 1
                && stored[0]["sender"] == SEAT
                && stored[0].to_string().contains(MARKER),
            "{tool} is stored once, from the original seat: {stored:?}"
        );
    }
}

// ---- Fixture control: green before and after the fix ----

/// A new server's start-up capture already migrates this very row, and its receipt equals the one
/// the tests below hand over. A red test below is therefore the established-server path alone.
#[test]
#[serial_test::serial]
fn control_a_fresh_capture_migrates_the_row_and_yields_the_same_receipt() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let row = rig.legacy_row(&seat);
    rig.publish(&row);
    let argv = json!([BIN, "mcp-tool-once", "--workspace", rig.ws]);
    let done = rig.run(&seat, Caller::Pi, argv, "\0\n".into(), json!({}));
    let captured: Value = serde_json::from_str(done["stdout"].as_str().unwrap())
        .unwrap_or_else(|_| panic!("fixture: capture: {done}"));
    assert_eq!(
        captured,
        rig.receipt(&row),
        "fixture: the receipt has the captured form"
    );
    rig.assert_migrated(&seat, &row);
}

// ---- Positive: red on 0c117ab8 ----

#[test]
#[serial_test::serial]
fn get_team_status_first_after_the_upgrade_migrates_the_seat() {
    old_server_is_served(["get_team_status", "send_message", "report_result"]);
}

#[test]
#[serial_test::serial]
fn send_message_first_after_the_upgrade_migrates_the_seat() {
    old_server_is_served(["send_message", "report_result", "get_team_status"]);
}

#[test]
#[serial_test::serial]
fn report_result_first_after_the_upgrade_migrates_the_seat() {
    old_server_is_served(["report_result", "get_team_status", "send_message"]);
}

// ---- Negative: must stay refused ----

#[test]
#[serial_test::serial]
fn a_pi_launched_for_another_session_is_refused() {
    let rig = Rig::new();
    let seat = rig.pi("seat", OTHER_SESSION);
    let row = rig.legacy_row(&seat);
    rig.publish(&row);
    rig.assert_refused(
        &seat,
        Caller::Pi,
        &rig.receipt(&row),
        json!({}),
        "the pane's Pi runs another session",
    );
}

#[test]
#[serial_test::serial]
fn a_pi_now_in_another_session_is_refused() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let row = rig.legacy_row(&seat);
    rig.publish(&row);
    rig.assert_refused(
        &seat,
        Caller::Pi,
        &rig.receipt(&row),
        json!({"PI_SESSION_ID": OTHER_SESSION}),
        "the calling Pi reports another session",
    );
}

#[test]
#[serial_test::serial]
fn a_row_whose_nonce_is_not_the_live_panes_is_refused() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let mut row = rig.legacy_row(&seat);
    row["binding_nonce"] = json!("m46-earlier-nonce");
    rig.publish(&row);
    rig.assert_refused(
        &seat,
        Caller::Pi,
        &rig.receipt(&row),
        json!({}),
        "row and receipt agree on a nonce the live pane does not carry",
    );
}

#[test]
#[serial_test::serial]
fn a_receipt_from_an_earlier_binding_of_the_seat_is_refused() {
    for (key, stale) in [
        ("binding_nonce", json!("m46-earlier-nonce")),
        ("spawn_epoch", json!(2)),
    ] {
        let rig = Rig::new();
        let seat = rig.pi("seat", SESSION);
        let row = rig.legacy_row(&seat);
        rig.publish(&row);
        let mut earlier = row.clone();
        earlier[key] = stale;
        rig.assert_refused(
            &seat,
            Caller::Pi,
            &rig.receipt(&earlier),
            json!({}),
            &format!("the receipt's {key} is not the row's"),
        );
    }
}

#[test]
#[serial_test::serial]
fn a_dead_pi_is_refused_from_its_orphan_and_from_the_surviving_pane_shell() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let row = rig.legacy_row(&seat);
    rig.publish(&row);
    let pid = seat.pi.to_string();
    assert!(Command::new("kill")
        .args(["-9", &pid])
        .status()
        .unwrap()
        .success());
    until("the Pi to exit", || {
        !Command::new("kill")
            .args(["-0", &pid])
            .output()
            .unwrap()
            .status
            .success()
    });
    assert_eq!(
        rig.tmux(&[
            "display-message",
            "-p",
            "-t",
            &seat.pane,
            "#{pane_dead} #{pane_pid}"
        ]),
        format!("0 {}", seat.root),
        "fixture: the pane outlives its Pi"
    );
    let receipt = rig.receipt(&row);
    rig.assert_refused(
        &seat,
        Caller::Pi,
        &receipt,
        json!({}),
        "a server orphaned by the dead Pi",
    );
    rig.assert_refused(
        &seat,
        Caller::Shell,
        &receipt,
        json!({}),
        "the pane shell without a Pi",
    );
}

#[test]
#[serial_test::serial]
fn a_caller_beneath_the_pane_shell_but_not_the_live_pi_is_refused() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let row = rig.legacy_row(&seat);
    rig.publish(&row);
    rig.assert_refused(
        &seat,
        Caller::Shell,
        &rig.receipt(&row),
        json!({}),
        "the pane has the right live Pi, but the caller is not its descendant",
    );
}

#[test]
#[serial_test::serial]
fn a_pi_in_another_pane_cannot_use_the_seats_receipt() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let foreign = rig.pi("foreign", SESSION);
    let row = rig.legacy_row(&seat);
    rig.publish(&row);
    rig.assert_refused(
        &foreign,
        Caller::Pi,
        &rig.receipt(&row),
        json!({}),
        "another pane's Pi, even one resumed from the same session",
    );
}

#[test]
#[serial_test::serial]
fn a_row_that_mixes_two_panes_is_refused() {
    let rig = Rig::new();
    let seat = rig.pi("seat", SESSION);
    let other = rig.pi("other", SESSION);
    for (key, value) in [
        ("pane_pid", json!(other.root)),
        ("pane_id", json!(other.pane)),
    ] {
        let mut row = rig.legacy_row(&seat);
        row[key] = value;
        if key == "pane_pid" {
            row["pane_birth_identity"] = json!(process_birth_identity(other.root).unwrap());
        }
        rig.publish(&row);
        rig.assert_refused(
            &seat,
            Caller::Pi,
            &rig.receipt(&row),
            json!({}),
            &format!("the row's {key} belongs to another pane"),
        );
    }
}
