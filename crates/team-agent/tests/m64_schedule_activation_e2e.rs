// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME, PATH
// and TEAM_AGENT_AGENDA_RUNTIME_DIR under this test's own root. TMUX and TEAM_AGENT_WORKSPACE are never inherited,
// and the only launchctl on PATH is a recording stand-in, so no launchd job is created, read or removed.
//! M64: `team-agent schedule add` when the agenda runner is alive but slow to answer.
//!
//! `add` stores the job, starts the runner and waits up to eight seconds for its answer. On macOS the runner can
//! stall inside that window: launchd starts it as its own privacy subject, so its first open of a workspace under
//! ~/Documents blocks until the user answers the permission prompt. If its socket is already bound by then, the
//! repeated wakes fill the socket's 4 KB receive buffer and the kernel refuses the next one with ENOBUFS,
//! "No buffer space available (os error 55)". That refusal means "bound, not reading yet": it is one more way of
//! not having answered so far, not a different failure.
//!
//! The runner here is the real `agenda-run`. SIGSTOP after it has bound its socket stands in for the prompt: both
//! leave a live process that holds the bound socket and reads nothing. The prompt itself is not reproduced.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/proc_guard.rs"]
mod proc_guard;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use proc_guard::FixtureGroup;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEAM: &str = "alpha";
/// Well past the point where the unread wakes fill the buffer, well inside the eight-second wait.
const STALL: Duration = Duration::from_secs(5);
const NOT_ACKNOWLEDGED: &str = "agenda activation was not acknowledged";

/// Loads and unloads in memory. As with launchd, kickstart leaves a runner that is already up alone; it starts
/// one only when the test asks for it, after FAKE_DELAY seconds.
const LAUNCHCTL: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_DIR/manager.log"
case "$1" in
  print) case "$2" in gui/*/*) [ -f "$FAKE_DIR/loaded" ] && exit 0; echo "Could not find service" >&2; exit 113;; esac;;
  bootstrap) : > "$FAKE_DIR/loaded";;
  kickstart)
    if [ -n "$FAKE_DELAY" ]; then
      (/bin/sleep "$FAKE_DELAY"; exec "$FAKE_RUNNER" agenda-run --workspace "$FAKE_WORKSPACE" --team alpha) </dev/null >/dev/null 2>&1 &
    fi;;
  bootout) /bin/rm -f "$FAKE_DIR/loaded";;
esac
exit 0
"#;

struct Lab {
    path: PathBuf,
    workspace: PathBuf,
    fake: PathBuf,
    /// Every process group this lab started; dropping them kills what is left, stopped or not.
    groups: Vec<FixtureGroup>,
}

impl Lab {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // Short: a Unix socket name must fit under the runtime directory.
        let path = std::env::temp_dir().join(format!("m{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        for dir in [path.clone(), path.join("r"), path.join("fake"), path.join("ws")] {
            std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
        }
        // Only the workspace is canonical: resolving the root would add /private to the default TMPDIR and push
        // the socket names under it past the 104-byte limit.
        let (workspace, fake) = (path.join("ws").canonicalize().unwrap(), path.join("fake"));
        std::fs::create_dir_all(workspace.join(".team/runtime")).unwrap();
        let state = json!({"active_team_key": TEAM, "teams": {TEAM: {"team_key": TEAM, "team_id": TEAM,
            "agents": {"c1": {"owner_team_id": TEAM, "status": "running"}}}}});
        std::fs::write(workspace.join(".team/runtime/state.json"), state.to_string()).unwrap();
        let launchctl = fake.join("launchctl");
        std::fs::write(&launchctl, LAUNCHCTL).unwrap();
        std::fs::set_permissions(&launchctl, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { path, workspace, fake, groups: Vec::new() }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .env_clear()
            .env("PATH", &self.fake)
            .env("HOME", &self.path)
            .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", self.path.join("r"))
            .env("FAKE_DIR", &self.fake)
            .env("FAKE_RUNNER", env!("CARGO_BIN_EXE_team-agent"))
            .env("FAKE_WORKSPACE", &self.workspace)
            .current_dir(&self.path);
        command
    }

    fn spawn(&self, command: &mut Command) -> FixtureGroup {
        FixtureGroup::spawn(command, &self.path, Duration::from_secs(60))
    }

    fn start(&self, args: &[&str], delay: Option<&str>) -> FixtureGroup {
        let mut command = self.command();
        command
            .arg("schedule")
            .args(args)
            .arg("--workspace")
            .arg(&self.workspace)
            .args(["--team", TEAM, "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(delay) = delay {
            command.env("FAKE_DELAY", delay);
        }
        self.spawn(&mut command)
    }

    /// The exit code and JSON receipt of a started command.
    fn finish(&mut self, mut group: FixtureGroup) -> (Option<i32>, Value) {
        let (mut stdout, mut stderr) = (String::new(), String::new());
        group.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        group.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        let code = group.wait().unwrap().code();
        self.groups.push(group);
        let receipt = serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("no JSON receipt: {stdout:?} {stderr:?}"));
        (code, receipt)
    }

    fn schedule(&mut self, args: &[&str], delay: Option<&str>) -> (Option<i32>, Value) {
        let group = self.start(args, delay);
        self.finish(group)
    }

    /// A real runner that has bound its socket and is then stopped before it can read from it.
    fn stalled_runner(&mut self) -> Pid {
        let group = self.spawn(self.command().args(["agenda-run", "--workspace"]).arg(&self.workspace).args(["--team", TEAM]));
        let pid = Pid::from_raw(group.id() as i32);
        self.groups.push(group);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !std::fs::read_dir(self.path.join("r")).unwrap().flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "sock"))
        {
            assert!(Instant::now() < deadline, "fixture: the runner never bound its socket");
            std::thread::sleep(Duration::from_millis(10));
        }
        kill(pid, Signal::SIGSTOP).unwrap();
        pid
    }

    fn manager_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.fake.join("manager.log")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn registrations(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path.join("Library/LaunchAgents"))
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    }

    /// (id, status) of every stored reminder.
    fn listed(&mut self) -> Vec<(Value, Value)> {
        let (_, list) = self.schedule(&["list"], None);
        list["schedules"].as_array().unwrap_or_else(|| panic!("{list}")).iter()
            .map(|job| (job["id"].clone(), job["status"].clone())).collect()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.groups.clear();
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn assert_supervised(code: Option<i32>, receipt: &Value, context: &str) {
    assert_eq!(
        (code, &receipt["ok"], &receipt["activation"], &receipt["error"]),
        (Some(0), &json!(true), &json!("supervised"), &Value::Null),
        "{context}; receipt={receipt}"
    );
}

#[test]
fn r_a_runner_that_resumes_within_the_wait_still_gets_the_reminder_supervised() {
    let mut lab = Lab::new();
    let runner = lab.stalled_runner();
    let began = Instant::now();
    let add = lab.start(&["add", "--in", "1h", "--text", "check the build"], None);
    let resume = std::thread::spawn(move || {
        std::thread::sleep(STALL);
        kill(runner, Signal::SIGCONT).unwrap();
    });
    let (code, receipt) = lab.finish(add);
    let took = began.elapsed();
    resume.join().unwrap();
    assert_supervised(code, &receipt, &format!(
        "the runner reads again after {STALL:?}, inside the eight-second wait, but add ended after {took:?}"));
    assert_eq!(lab.listed(), [(receipt["id"].clone(), json!("active"))]);
}

#[test]
fn r_a_runner_that_never_reads_is_reported_and_cleaned_up_as_unacknowledged() {
    let mut lab = Lab::new();
    lab.stalled_runner();
    let (code, receipt) = lab.schedule(&["add", "--in", "1h", "--text", "check the build"], None);
    let (calls, registrations) = (lab.manager_calls(), lab.registrations());
    assert_eq!(
        (code, &receipt["ok"], &receipt["stored"], &receipt["activation"]),
        (Some(1), &json!(false), &json!(true), &json!("inactive")),
        "{receipt}"
    );
    let unloaded = calls.iter().any(|call| call.starts_with("bootout "));
    assert_eq!(
        (receipt["error"].as_str(), unloaded, registrations.len()),
        (Some(NOT_ACKNOWLEDGED), true, 0),
        "(error, registration unloaded, registration files left): a full socket is an unanswered wake, and an \
         unanswered activation leaves no registration behind; calls={calls:?}"
    );
    assert_eq!(lab.listed(), [(receipt["id"].clone(), json!("active"))]);
}

#[test]
fn g_a_runner_that_binds_late_is_waited_for() {
    let mut lab = Lab::new();
    let (code, receipt) = lab.schedule(&["add", "--in", "1h", "--text", "check the build"], Some("5"));
    assert_supervised(code, &receipt, "the runner starts five seconds late, inside the wait");
    assert_eq!(lab.registrations().len(), 1);
}

#[test]
fn g_add_list_and_cancel_work_with_a_responsive_runner() {
    let mut lab = Lab::new();
    let (code, receipt) = lab.schedule(&["add", "--in", "1h", "--text", "check the build"], Some("0"));
    assert_supervised(code, &receipt, "a responsive runner answers");
    let id = receipt["id"].clone();
    assert_eq!(lab.listed(), [(id.clone(), json!("active"))]);
    let (code, cancelled) = lab.schedule(&["cancel", id.as_str().unwrap()], None);
    assert_eq!(code, Some(0), "{cancelled}");
    assert!(!lab.listed().contains(&(id, json!("active"))));
    assert!(!lab.manager_calls().iter().any(|call| call.starts_with("bootout")));
}
