// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME, PATH
// and TEAM_AGENT_AGENDA_RUNTIME_DIR under this test's own root. TMUX and TEAM_AGENT_WORKSPACE are never inherited,
// and the only launchctl or systemctl on PATH is a recording stand-in, so no real supervisor job is touched.
//! M64: what `team-agent schedule add` does with each way the agenda runner can answer, or not answer.
//!
//! The runner's side of the handshake is played by the test, on the endpoint the registration names, so each
//! outcome is exact: accepted, refused, unreadable, late, or never. The cases that stall a real `agenda-run` are in
//! m64_schedule_activation_e2e.rs. The macOS permission prompt itself is not reproduced.
//!
//! `r_` cases state behavior M64 adds; `g_` cases are controls that already hold. The full-buffer failure is
//! macOS's: Linux blocks the sender instead, so there the two stall cases only pin the wait and the cleanup.
#![cfg(any(target_os = "macos", target_os = "linux"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/proc_guard.rs"]
mod proc_guard;

use proc_guard::FixtureGroup;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const NOT_ACKNOWLEDGED: &str = "agenda activation was not acknowledged";
/// Well past the point where unread wakes fill the buffer on macOS, well inside the eight-second wait.
const STALL: Duration = Duration::from_secs(5);
/// Just under the contract's eight seconds: ending sooner means add gave up early.
const FULL_WAIT: Duration = Duration::from_millis(7_500);
const ADD: &[&str] = &["add", "--in", "1h", "--text", "check the build"];

/// Loads and unloads in memory and never starts a runner. FAKE_REFUSE makes the start request fail.
const MANAGER: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_DIR/manager.log"
case "$*" in
  "print gui/"*/*) [ -f "$FAKE_DIR/loaded" ] && exit 0; echo "Could not find service" >&2; exit 113;;
  bootstrap*) : > "$FAKE_DIR/loaded";;
  bootout*) /bin/rm -f "$FAKE_DIR/loaded";;
  kickstart*|"--user start "*) [ -z "$FAKE_REFUSE" ] || { echo "refused by the test manager" >&2; exit 1; };;
esac
exit 0
"#;

#[derive(Clone, Copy)]
enum Answer {
    Accept,
    Refuse(&'static str),
    Unreadable,
    /// Bound, but reading nothing until told otherwise.
    Stall,
}

/// The runner's end of the handshake. It binds as soon as the registration's name is known.
struct Responder {
    control: Option<Sender<Answer>>,
    thread: Option<JoinHandle<()>>,
}

impl Responder {
    fn spawn(log: PathBuf, runtime: PathBuf, mut answer: Answer) -> Self {
        let (control, changes) = channel();
        let thread = std::thread::spawn(move || {
            let mut socket: Option<UnixDatagram> = None;
            let mut buffer = [0; 4096];
            loop {
                match changes.recv_timeout(Duration::from_millis(10)) {
                    Ok(next) => answer = next,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                let Some(socket) = &socket else {
                    socket = endpoint(&log, &runtime).map(|path| {
                        let socket = UnixDatagram::bind(path).unwrap();
                        socket.set_nonblocking(true).unwrap();
                        socket
                    });
                    continue;
                };
                if matches!(answer, Answer::Stall) {
                    continue;
                }
                while let Ok((size, peer)) = socket.recv_from(&mut buffer) {
                    let request: Value = serde_json::from_slice(&buffer[..size]).unwrap();
                    let mut reply = json!({"v": 1, "ok": true, "nonce": request["nonce"], "job_id": request["job_id"]});
                    if let Answer::Refuse(reason) = answer {
                        reply["ok"] = json!(false);
                        reply["error"] = json!(reason);
                    }
                    let bytes = match answer {
                        Answer::Unreadable => b"not a reply".to_vec(),
                        _ => serde_json::to_vec(&reply).unwrap(),
                    };
                    // Add stops listening after its first answer; the repeats have no one left to reach.
                    if let Some(path) = peer.as_pathname() {
                        let _ = socket.send_to(&bytes, path);
                    }
                }
            }
        });
        Self { control: Some(control), thread: Some(thread) }
    }

    fn set(&self, answer: Answer) {
        self.control.as_ref().unwrap().send(answer).unwrap();
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.control.take();
        let _ = self.thread.take().unwrap().join();
    }
}

/// The socket of the service add asked the manager to start: its name is the first half of the label's digest.
fn endpoint(log: &Path, runtime: &Path) -> Option<PathBuf> {
    let calls = std::fs::read_to_string(log).ok()?;
    let digest = calls.split("team-agent.agenda.").nth(1)?.get(..64)?;
    Some(runtime.join(format!("{}.sock", &digest[..32])))
}

struct Lab {
    path: PathBuf,
    workspace: PathBuf,
    fake: PathBuf,
    groups: Vec<FixtureGroup>,
}

struct Ended {
    code: Option<i32>,
    stdout: String,
    took: Duration,
}

impl Ended {
    fn receipt(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|_| panic!("no JSON receipt: {:?}", self.stdout))
    }
}

impl Lab {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // Short, and not canonicalized: macOS would add /private, and a Unix socket name must still fit.
        let path = std::env::temp_dir().join(format!("n{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        for dir in [path.clone(), path.join("r"), path.join("fake"), path.join("ws")] {
            std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        let (workspace, fake) = (path.join("ws"), path.join("fake"));
        std::fs::create_dir_all(workspace.join(".team/runtime")).unwrap();
        let state = json!({"active_team_key": "alpha", "teams": {"alpha": {"team_key": "alpha", "team_id": "alpha",
            "agents": {"c1": {"owner_team_id": "alpha", "status": "running"}}}}});
        std::fs::write(workspace.join(".team/runtime/state.json"), state.to_string()).unwrap();
        let manager = fake.join(if cfg!(target_os = "macos") { "launchctl" } else { "systemctl" });
        std::fs::write(&manager, MANAGER).unwrap();
        std::fs::set_permissions(&manager, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { path, workspace, fake, groups: Vec::new() }
    }

    fn responder(&self, answer: Answer) -> Responder {
        Responder::spawn(self.fake.join("manager.log"), self.path.join("r"), answer)
    }

    fn run(&mut self, args: &[&str], json: bool, refuse_start: bool) -> Ended {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .env_clear()
            .env("PATH", &self.fake)
            .env("HOME", &self.path)
            .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", self.path.join("r"))
            .env("FAKE_DIR", &self.fake)
            .current_dir(&self.path)
            .arg("schedule")
            .args(args)
            .arg("--workspace")
            .arg(&self.workspace)
            .args(["--team", "alpha"])
            .stdout(Stdio::piped());
        if json {
            command.arg("--json");
        }
        if refuse_start {
            command.env("FAKE_REFUSE", "1");
        }
        let began = Instant::now();
        let mut group = FixtureGroup::spawn(&mut command, &self.path, Duration::from_secs(60));
        let mut stdout = String::new();
        group.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        let code = group.wait().unwrap().code();
        let took = began.elapsed();
        self.groups.push(group);
        Ended { code, stdout, took }
    }

    fn add(&mut self) -> Ended {
        self.run(ADD, true, false)
    }

    /// Adds one reminder that a healthy runner accepts, so this team already has a registration.
    fn add_supervised(&mut self) -> Value {
        let ended = self.add();
        let receipt = ended.receipt();
        assert_eq!((ended.code, &receipt["activation"]), (Some(0), &json!("supervised")), "fixture: {receipt}");
        assert!(self.registered(), "fixture: a supervised reminder has a registration");
        receipt["id"].clone()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.fake.join("manager.log")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn unregister_calls(&self) -> usize {
        self.calls().iter().filter(|call| call.starts_with("bootout ") || call.starts_with("--user disable ")).count()
    }

    fn registered(&self) -> bool {
        let dir = if cfg!(target_os = "macos") { "Library/LaunchAgents" } else { ".config/systemd/user" };
        std::fs::read_dir(self.path.join(dir)).is_ok_and(|mut entries| entries.next().is_some())
    }

    fn assert_registration_removed(&self, context: &str) {
        assert_eq!(
            (self.unregister_calls(), self.registered()),
            (1, false),
            "(unregister calls, registration file left): {context}; calls={:?}",
            self.calls()
        );
    }

    fn assert_registration_kept(&self, context: &str) {
        assert_eq!(
            (self.unregister_calls(), self.registered()),
            (0, true),
            "(unregister calls, registration file left): {context}; calls={:?}",
            self.calls()
        );
    }

    fn active(&mut self) -> Vec<Value> {
        let list = self.run(&["list"], true, false).receipt();
        let mut ids: Vec<Value> = list["schedules"].as_array().unwrap_or_else(|| panic!("{list}")).iter()
            .filter(|job| job["status"] == "active").map(|job| job["id"].clone()).collect();
        ids.sort_by_key(Value::to_string);
        ids
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.groups.clear();
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The contract's exact text. Only macOS may name the permission prompt.
fn hint(id: &str) -> String {
    let privacy = if cfg!(target_os = "macos") {
        "macOS may be waiting for you to allow access to this workspace folder. Allow it when asked, or in System Settings > Privacy & Security > Files and Folders. "
    } else {
        ""
    };
    format!(
        "{privacy}To retry, run team-agent schedule cancel {id} and add the reminder again. The next successful add \
         also starts every stored reminder and sends overdue ones at once, so check team-agent schedule list first."
    )
}

/// Stored but inactive, exit 1; returns the error.
fn assert_inactive(ended: &Ended) -> String {
    let receipt = ended.receipt();
    assert_eq!(
        (ended.code, &receipt["ok"], &receipt["stored"], &receipt["activation"]),
        (Some(1), &json!(false), &json!(true), &json!("inactive")),
        "{receipt}"
    );
    receipt["error"].as_str().unwrap_or_else(|| panic!("no error text: {receipt}")).to_owned()
}

fn assert_no_hint(ended: &Ended) {
    let receipt = ended.receipt();
    assert!(receipt.get("hint").is_none(), "only a wait that ran out carries a hint: {receipt}");
}

#[test]
fn r_a_full_socket_is_waited_out_until_the_runner_answers() {
    let mut lab = Lab::new();
    let responder = lab.responder(Answer::Stall);
    let resume = std::thread::spawn(move || {
        std::thread::sleep(STALL);
        responder.set(Answer::Accept);
        responder
    });
    let ended = lab.add();
    let _responder = resume.join().unwrap();
    let receipt = ended.receipt();
    assert_eq!(
        (ended.code, &receipt["ok"], &receipt["activation"], receipt.get("error"), receipt.get("hint")),
        (Some(0), &json!(true), &json!("supervised"), None, None),
        "the runner reads after {STALL:?}, inside the wait, but add ended after {:?}: {receipt}",
        ended.took
    );
    lab.assert_registration_kept("the runner answered");
}

#[test]
fn r_a_runner_that_stops_reading_loses_even_an_earlier_registration() {
    let mut lab = Lab::new();
    let responder = lab.responder(Answer::Accept);
    let first = lab.add_supervised();
    responder.set(Answer::Stall);
    let ended = lab.add();
    assert_eq!(assert_inactive(&ended), NOT_ACKNOWLEDGED, "a full socket is an unanswered wake; took {:?}", ended.took);
    assert!(ended.took >= FULL_WAIT, "add gave up after {:?}", ended.took);
    lab.assert_registration_removed("the runner no longer answers");
    let mut both = vec![first, ended.receipt()["id"].clone()];
    both.sort_by_key(Value::to_string);
    assert_eq!(lab.active(), both, "removing the registration leaves both reminders stored and active");
}

#[test]
fn r_an_unreadable_answer_removes_the_registration() {
    let mut lab = Lab::new();
    let _responder = lab.responder(Answer::Unreadable);
    let ended = lab.add();
    let error = assert_inactive(&ended);
    assert!(!error.is_empty() && error != NOT_ACKNOWLEDGED, "the original error is reported, not a timeout: {error}");
    assert_no_hint(&ended);
    lab.assert_registration_removed("no valid answer was received");
}

#[test]
fn r_a_refusal_keeps_the_registration_whatever_its_text() {
    // Cleanup follows the kind of outcome. The same words from a live runner are still an answer.
    let mut lab = Lab::new();
    let _responder = lab.responder(Answer::Refuse(NOT_ACKNOWLEDGED));
    let ended = lab.add();
    assert_eq!(assert_inactive(&ended), NOT_ACKNOWLEDGED);
    assert!(ended.took < FULL_WAIT, "fixture: the runner answered, the wait did not run out: {:?}", ended.took);
    assert_no_hint(&ended);
    lab.assert_registration_kept("the runner answered, so it is alive and may be sending another reminder");
}

#[test]
fn r_a_wait_that_runs_out_adds_the_hint_to_the_json_receipt() {
    let mut lab = Lab::new();
    let ended = lab.add();
    assert_eq!(assert_inactive(&ended), NOT_ACKNOWLEDGED, "the hint does not rewrite the error");
    assert!(ended.took >= FULL_WAIT, "add gave up after {:?}", ended.took);
    lab.assert_registration_removed("no runner ever answered");
    let receipt = ended.receipt();
    assert_eq!(receipt["hint"].as_str(), Some(hint(receipt["id"].as_str().unwrap()).as_str()), "{receipt}");
}

#[test]
fn r_a_wait_that_runs_out_prints_the_hint_on_the_line_after_the_error() {
    let mut lab = Lab::new();
    let ended = lab.run(ADD, false, false);
    let active = lab.active();
    assert_eq!((ended.code, active.len()), (Some(1), 1), "{:?}", ended.stdout);
    let id = active[0].as_str().unwrap();
    let lines: Vec<&str> = ended.stdout.lines().collect();
    assert!(
        lines[0].contains(id) && lines[0].contains("stored but not activated") && lines[0].contains(NOT_ACKNOWLEDGED),
        "{lines:?}"
    );
    assert_eq!(lines[1..], [hint(id).as_str()], "one hint line follows the error");
}

#[test]
fn g_a_refusal_is_reported_and_keeps_the_registration() {
    let mut lab = Lab::new();
    let _responder = lab.responder(Answer::Refuse("agenda job not found"));
    let ended = lab.add();
    assert_eq!(assert_inactive(&ended), "agenda job not found");
    assert_no_hint(&ended);
    lab.assert_registration_kept("the runner is alive");
}

#[test]
fn g_a_manager_that_refuses_the_start_leaves_a_valid_registration_alone() {
    let mut lab = Lab::new();
    let _responder = lab.responder(Answer::Accept);
    lab.add_supervised();
    let ended = lab.run(ADD, true, true);
    let error = assert_inactive(&ended);
    assert!(error.contains("refused by the test manager"), "the manager's own reason is reported: {error}");
    assert_no_hint(&ended);
    lab.assert_registration_kept("the handshake never began");
}

#[test]
fn g_an_accepted_reminder_keeps_its_registration_and_carries_no_hint() {
    let mut lab = Lab::new();
    let _responder = lab.responder(Answer::Accept);
    let id = lab.add_supervised();
    let ended = lab.add();
    let receipt = ended.receipt();
    assert_eq!((ended.code, receipt.get("error"), receipt.get("hint")), (Some(0), None, None), "{receipt}");
    lab.assert_registration_kept("the runner accepted both");
    assert!(lab.active().contains(&id));
}

#[test]
fn g_cancelling_and_adding_again_leaves_one_active_reminder() {
    // The retry the hint describes.
    let mut lab = Lab::new();
    let stranded = lab.add().receipt()["id"].clone();
    let cancelled = lab.run(&["cancel", stranded.as_str().unwrap()], true, false);
    assert_eq!(cancelled.code, Some(0), "{}", cancelled.stdout);
    let _responder = lab.responder(Answer::Accept);
    let retried = lab.add_supervised();
    assert_eq!(lab.active(), [retried]);
}
