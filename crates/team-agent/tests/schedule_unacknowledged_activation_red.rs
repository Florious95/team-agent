//! A reminder whose activation is never acknowledged leaves no registration behind.
//! `team-agent schedule add` stores the job, registers the team's agenda runner with the user
//! supervisor and wakes it. When the started runner does not acknowledge within the activation
//! wait, `add` removes the registration it just created (the same unregister the runner uses when
//! it retires): no hung or persistent runner is left. The job stays stored with `ok: false`,
//! `activation: inactive` and `error: "agenda activation was not acknowledged"`. An acknowledged
//! activation keeps its registration.
//!
//! Driven through the shipped `team-agent schedule add` with HOME in a scratch root and a recording
//! `launchctl` first on PATH, so no real supervisor job is ever created. The recording manager
//! loads and unloads in memory; on kickstart it either starts nothing (the runner never answers)
//! or starts the runner the registration names, as the supervisor would. Every invocation runs in
//! a test-owned process group (`support/proc_guard.rs`), so a runner the recording manager starts
//! is killed with the group and bounded by its lifeline.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/proc_guard.rs"]
mod proc_guard;

use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

const LAUNCHCTL: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE_DIR/launchctl.log"
case "$1" in
  print) case "$2" in gui/*/*) [ -f "$FAKE_DIR/loaded" ] && exit 0; echo "Could not find service" >&2; exit 113;; esac; exit 0;;
  bootstrap) touch "$FAKE_DIR/loaded"; exit 0;;
  kickstart)
    if [ -n "$FAKE_RUNNER" ]; then
      "$FAKE_RUNNER" agenda-run --workspace "$FAKE_WORKSPACE" --team alpha </dev/null >/dev/null 2>&1 &
    fi
    exit 0;;
  bootout) rm -f "$FAKE_DIR/loaded"; exit 0;;
esac
exit 0
"#;

struct Root {
    path: PathBuf,
    workspace: PathBuf,
    fake: PathBuf,
    /// The owned process groups of the invocations (and of any runner they started).
    groups: Vec<proc_guard::FixtureGroup>,
}

impl Root {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ta-agenda-ack-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let (workspace, fake) = (path.join("ws"), path.join("fake"));
        std::fs::create_dir_all(workspace.join(".team/runtime")).unwrap();
        std::fs::create_dir_all(&fake).unwrap();
        let team = json!({"team_key": "alpha", "team_id": "alpha",
            "agents": {"c1": {"owner_team_id": "alpha", "status": "running"}}});
        std::fs::write(
            workspace.join(".team/runtime/state.json"),
            serde_json::to_vec(&json!({"active_team_key": "alpha", "teams": {"alpha": team}})).unwrap(),
        )
        .unwrap();
        let launchctl = fake.join("launchctl");
        std::fs::write(&launchctl, LAUNCHCTL).unwrap();
        std::fs::set_permissions(&launchctl, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { workspace: workspace.canonicalize().unwrap(), fake, path, groups: Vec::new() }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear();
        for key in ["TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let path = format!("{}:{}", self.fake.display(), std::env::var("PATH").unwrap_or_default());
        command.env("PATH", path).env("HOME", &self.path).env("FAKE_DIR", &self.fake).current_dir(&self.path);
        command
    }

    fn schedule(&mut self, args: &[&str], runner: bool) -> (ExitStatus, Value) {
        let mut command = self.command();
        if runner {
            command.env("FAKE_RUNNER", env!("CARGO_BIN_EXE_team-agent")).env("FAKE_WORKSPACE", &self.workspace);
        }
        command
            .arg("schedule")
            .args(args)
            .arg("--workspace")
            .arg(&self.workspace)
            .args(["--team", "alpha", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut group = proc_guard::FixtureGroup::spawn(&mut command, &self.path, Duration::from_secs(60));
        let (mut stdout, mut stderr) = (String::new(), String::new());
        group.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        group.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        let status = group.wait().unwrap();
        self.groups.push(group);
        let value = serde_json::from_str(&stdout)
            .unwrap_or_else(|_| json!({"unparsed_stdout": stdout, "stderr": stderr}));
        (status, value)
    }

    fn manager_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.fake.join("launchctl.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn registrations(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path.join("Library/LaunchAgents"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("team-agent.agenda.")))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // Ends every invocation's group, including a runner the recording manager started.
        self.groups.clear();
        // The runner's socket and the activation lock live in the shared per-user runtime folder.
        if let Some((uid, label)) = self.manager_calls().iter().find_map(|call| {
            let service = call.strip_prefix("kickstart gui/")?;
            let (uid, label) = service.split_once('/')?;
            Some((uid.to_owned(), label.to_owned()))
        }) {
            let runtime = PathBuf::from(format!("/private/tmp/ta-agenda-{uid}"));
            let digest = label.rsplit('.').next().unwrap_or_default();
            let _ = std::fs::remove_file(runtime.join(format!("{label}.lock")));
            let _ = std::fs::remove_file(runtime.join(format!("{}.sock", &digest[..digest.len().min(32)])));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn kickstarted_service(calls: &[String]) -> Option<(usize, String)> {
    calls
        .iter()
        .enumerate()
        .find_map(|(at, call)| call.strip_prefix("kickstart ").map(|service| (at, service.to_owned())))
}

fn assert_stored_active(root: &mut Root, id: &Value) {
    let (_, listed) = root.schedule(&["list"], false);
    let job = listed["schedules"]
        .as_array()
        .and_then(|jobs| jobs.iter().find(|job| &job["id"] == id))
        .unwrap_or_else(|| panic!("the job stays stored: {listed}"));
    assert_eq!(job["status"], json!("active"), "{listed}");
}

#[test]
fn r_an_unacknowledged_activation_removes_the_registration_it_created() {
    let mut root = Root::new("silent");
    let (status, receipt) = root.schedule(&["add", "--in", "1h", "--text", "check the build"], false);
    let calls = root.manager_calls();
    assert_eq!(
        (receipt["ok"].clone(), receipt["stored"].clone(), receipt["activation"].clone(), receipt["error"].clone()),
        (json!(false), json!(true), json!("inactive"), json!("agenda activation was not acknowledged")),
        "fixture: the runner never answers, so the activation is not acknowledged; exit={:?} calls={calls:?}",
        status.code()
    );
    let (kicked_at, service) = kickstarted_service(&calls).unwrap_or_else(|| panic!("fixture: the runner was started: {calls:?}"));
    assert!(
        calls[kicked_at..].iter().any(|call| call == &format!("bootout {service}")),
        "an unacknowledged activation unloads the registration it created ({service}); calls={calls:?}"
    );
    assert_eq!(
        root.registrations(),
        Vec::<PathBuf>::new(),
        "an unacknowledged activation removes its registration file; calls={calls:?}"
    );
    assert_stored_active(&mut root, &receipt["id"]);
}

#[test]
fn g_an_acknowledged_activation_keeps_its_registration() {
    let mut root = Root::new("served");
    let (_, receipt) = root.schedule(&["add", "--in", "1h", "--text", "check the build"], true);
    let calls = root.manager_calls();
    assert_eq!(
        (receipt["ok"].clone(), receipt["activation"].clone()),
        (json!(true), json!("supervised")),
        "fixture: the started runner answers the wake; calls={calls:?} receipt={receipt}"
    );
    assert!(!calls.iter().any(|call| call.starts_with("bootout")), "{calls:?}");
    assert_eq!(root.registrations().len(), 1, "the registration stays; calls={calls:?}");
    assert_stored_active(&mut root, &receipt["id"]);
}
