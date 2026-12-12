//! Exercise the real producer and runner; no mock scheduler, polling producer or retry wake.
use super::{proc_guard::FixtureGroup, Root};
use serde_json::Value;
use std::fs::{self, File, TryLockError};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn supervised(mut producer: FixtureGroup) -> String {
    let (status, receipt) = Root::receipt(&mut producer);
    assert!(
        status.success() && receipt["activation"] == "supervised",
        "{receipt}"
    );
    receipt["id"].as_str().unwrap().to_owned()
}

impl Root {
    fn agenda(&self, team: &str) -> PathBuf {
        self.workspace.join(".team/agenda").join(team)
    }

    fn runner(&self, team: &str) -> FixtureGroup {
        self.spawn(
            self.command()
                .args(["agenda-run", "--workspace"])
                .arg(&self.workspace)
                .args(["--team", team]),
        )
    }

    fn add(&self, team: &str, delay: &str, text: &str) -> FixtureGroup {
        self.spawn(&mut self.schedule_command(team, &["add", "--in", delay, "--text", text]))
    }

    fn runtime_files(&self) -> Vec<PathBuf> {
        fs::read_dir(self.path.join("r"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    fn start(&self, team: &str) -> (FixtureGroup, PathBuf, PathBuf) {
        let before = self.runtime_files();
        let runner = self.runner(team);
        supervised(self.add(team, "1h", "keep pending"));
        let created = self.runtime_files();
        let entry = |ext: &str| {
            created
                .iter()
                .find(|p| !before.contains(p) && p.extension().is_some_and(|s| s == ext))
                .unwrap_or_else(|| panic!("missing {team} .{ext} in isolated runtime: {created:?}"))
                .clone()
        };
        (runner, entry("lock"), entry("sock"))
    }

    fn archived(&self, team: &str, id: &str) -> Value {
        let done = self.agenda(team).join(format!("done/{id}.json"));
        until(
            &format!("{team}/{id} to finish without another wake"),
            || done.is_file(),
        );
        serde_json::from_slice(&fs::read(done).unwrap()).unwrap()
    }

    fn await_done(&self, team: &str, id: &str) {
        let job = self.archived(team, id);
        assert_eq!(job["status"], "done", "{job}");
        assert_eq!(job["result"]["status"], "stored", "{job}");
        assert_eq!(job["occurrence"], 0, "{job}");
    }

    fn assert_inbox(&self, team: &str, expected: &[(&str, &str)]) {
        let inbox =
            team_agent::inbox_store::read(&self.workspace, "leader", 20, Some(team)).unwrap();
        let rows = inbox["messages"].as_array().unwrap();
        assert_eq!(rows.len(), expected.len(), "{inbox}");
        for (id, text) in expected {
            let message_id = format!("agenda:{id}:0");
            assert!(
                rows.iter().any(|row| row["message_id"] == message_id
                    && row["sender"] == "scheduler"
                    && row["content"] == *text),
                "{inbox}"
            );
        }
    }
}

#[test]
fn supervisor_registration_passes_the_exact_runtime_directory_to_the_runner() {
    let root = Root::new();
    let runtime = root.path.join("r");
    fs::remove_dir(&runtime).unwrap();
    let _runner = root.runner("alpha");
    supervised(root.add("alpha", "1h", "keep pending"));
    let metadata = runtime
        .metadata()
        .expect("create the selected runtime directory");
    assert_eq!(metadata.uid(), root.path.metadata().unwrap().uid());
    assert_eq!(metadata.mode() & 0o777, 0o700);
    #[cfg(target_os = "macos")]
    {
        let registration = fs::read_to_string(&root.registrations()[0]).unwrap();
        let env = registration
            .split_once("<key>EnvironmentVariables</key>")
            .unwrap()
            .1
            .split_once("</dict>")
            .unwrap()
            .0;
        assert!(
            env.split_once("<key>TEAM_AGENT_AGENDA_RUNTIME_DIR</key>")
                .is_some_and(|(_, value)| value
                    .trim_start()
                    .starts_with(&format!("<string>{}</string>", runtime.display()))),
            "launchd must bind its runner in the producer's runtime directory: {env}"
        );
    }
    #[cfg(target_os = "linux")]
    {
        let service = fs::read_dir(root.path.join(".config/systemd/user"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|p| p.extension().is_some_and(|s| s == "service"))
            .unwrap();
        let unit = fs::read_to_string(service).unwrap();
        let binding = format!("TEAM_AGENT_AGENDA_RUNTIME_DIR={}", runtime.display());
        assert!(
            unit.lines()
                .any(|line| line.starts_with("Environment=") && line.contains(&binding)),
            "systemd must bind its runner in the producer's runtime directory: {unit}"
        );
    }
}

fn assert_runtime_refused(root: &Root, runtime: &Path) {
    let mut command = root.schedule_command("alpha", &["add", "--in", "1h", "--text", "invalid"]);
    command
        .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", runtime)
        .env("FAKE_OFFLINE", "1");
    let (status, receipt) = Root::receipt(&mut root.spawn(&mut command));
    assert_eq!(status.code(), Some(1), "{receipt}");
    assert!(
        !root.fake.join("manager.log").exists(),
        "invalid runtime reached the manager: {receipt}"
    );
    assert!(root.runtime_files().is_empty());
}

#[test]
fn relative_runtime_directory_refuses_before_activation() {
    // `r` exists in the child's cwd. Only its absolute spelling is valid.
    assert_runtime_refused(&Root::new(), Path::new("r"));
}

#[test]
fn world_writable_runtime_directory_refuses_before_activation() {
    let root = Root::new();
    let runtime = root.path.join("r");
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o777)).unwrap();
    assert_runtime_refused(&root, &runtime);
}

fn retry_without_wake(busy: bool) {
    let root = Root::new();
    // An offline manager lets us install the obstruction before the first claim.
    let mut command = root.schedule_command("alpha", &["add", "--in", "1ms", "--text", "blocked"]);
    let (status, receipt) = Root::receipt(&mut root.spawn(command.env("FAKE_OFFLINE", "1")));
    assert_eq!(status.code(), Some(1), "{receipt}");
    assert!(
        receipt["stored"] == true && receipt["activation"] == "inactive",
        "{receipt}"
    );
    let id = receipt["id"].as_str().unwrap();
    let agenda = root.agenda("alpha");
    let job = agenda.join(format!("jobs/{id}.json"));
    let before = fs::read(&job).unwrap();
    fs::create_dir_all(agenda.join("locks")).unwrap();
    let lock = agenda.join(format!("locks/{id}.lock"));
    let held = if busy {
        let file = File::create(&lock).unwrap();
        file.try_lock().unwrap();
        Some(file)
    } else {
        // A reversible open failure even as root, not just flock contention.
        fs::create_dir(&lock).unwrap();
        None
    };

    let mut runner = root.runner("alpha");
    // A later, healthy occurrence must finish while the first is still blocked.
    let control = supervised(root.add("alpha", "500ms", "control"));
    root.await_done("alpha", &control);
    assert_eq!(fs::read(&job).unwrap(), before);
    root.assert_inbox("alpha", &[(&control, "control")]);
    if let Some(file) = held {
        drop(file);
    } else {
        fs::remove_dir(&lock).unwrap();
    }
    // No schedule command, datagram, restart or future job before this archive.
    root.await_done("alpha", id);
    assert!(runner.try_wait().unwrap().is_none());
    supervised(root.add("alpha", "1h", "rescan"));
    root.assert_inbox("alpha", &[(&control, "control"), (id, "blocked")]);
    root.assert_inbox("beta", &[]);
}

#[test]
fn preclaim_open_failure_retries_without_a_producer_wake() {
    retry_without_wake(false);
}

#[test]
fn busy_claim_retries_without_a_producer_wake() {
    retry_without_wake(true);
}

fn interrupt(mut runner: FixtureGroup, socket: &Path) {
    runner.kill().unwrap();
    runner.wait().unwrap();
    let error = UnixDatagram::unbound()
        .unwrap()
        .connect(socket)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
}

fn inode(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

#[test]
fn interrupted_runner_rebinds_during_publication_without_disturbing_a_peer() {
    let root = Root::new();
    let (_beta, beta_lock, beta_socket) = root.start("beta");
    let peer = File::open(&beta_lock).unwrap();
    peer.try_lock().unwrap();
    let socket_id = inode(&beta_socket);
    let (alpha, lock, socket) = root.start("alpha");
    // Stop the old occurrence between its durable claim and the inbox append.
    // A new runner may retry unclaimed jobs, never this ambiguous one.
    let locks = root.workspace.join(".team/inbox/alpha/.locks");
    fs::create_dir_all(&locks).unwrap();
    let inbox = File::create(locks.join("leader.lock")).unwrap();
    inbox.try_lock().unwrap();
    let interrupted = supervised(root.add("alpha", "1ms", "interrupted"));
    let job = root
        .agenda("alpha")
        .join(format!("jobs/{interrupted}.json"));
    until("durable claim", || {
        serde_json::from_slice::<Value>(&fs::read(&job).unwrap()).unwrap()["status"] == "running"
    });
    interrupt(alpha, &socket);
    drop(inbox);
    assert!(
        lock.is_file(),
        "interruption must leave a reusable lock fixture"
    );

    // With no listener, the real publisher holds activation until a replacement answers.
    let producer = root.add("alpha", "1ms", "after crash");
    until("a producer awaiting acknowledgement", || {
        root.runtime_files()
            .iter()
            .any(|p| p.extension().is_some_and(|s| s == "reply"))
    });
    let activation = File::open(&lock).unwrap();
    assert!(matches!(
        activation.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    let _replacement = root.runner("alpha");
    let id = supervised(producer);
    root.await_done("alpha", &id);
    let skipped = root.archived("alpha", &interrupted);
    assert_eq!(skipped["status"], "failed", "{skipped}");
    assert_eq!(skipped["result"]["submission"], "unknown", "{skipped}");
    assert_eq!(inode(&lock), activation.metadata().unwrap().ino());
    UnixDatagram::unbound().unwrap().connect(&socket).unwrap();
    assert_eq!(inode(&beta_lock), peer.metadata().unwrap().ino());
    assert_eq!(inode(&beta_socket), socket_id);
    assert!(matches!(
        File::open(&beta_lock).unwrap().try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    root.assert_inbox("beta", &[]);
    drop(peer);
    let other = supervised(root.add("beta", "1ms", "peer still live"));
    root.await_done("beta", &other);
    root.assert_inbox("beta", &[(&other, "peer still live")]);
    root.assert_inbox("alpha", &[(&id, "after crash")]);
}

#[test]
fn only_the_interrupted_team_can_reclaim_its_stale_socket() {
    let root = Root::new();
    let (beta, _, socket) = root.start("beta");
    interrupt(beta, &socket);
    let stale = inode(&socket);
    let (_alpha, _, _) = root.start("alpha");
    assert_eq!(inode(&socket), stale);

    let _replacement = root.runner("beta");
    let id = supervised(root.add("beta", "1ms", "recovered"));
    root.await_done("beta", &id);
    root.assert_inbox("beta", &[(&id, "recovered")]);
    root.assert_inbox("alpha", &[]);
}

#[test]
fn a_live_endpoint_or_unrelated_file_is_not_a_stale_socket() {
    let root = Root::new();
    let (runner, _, socket) = root.start("alpha");
    interrupt(runner, &socket);
    fs::remove_file(&socket).unwrap();
    let refused = || {
        let prior = inode(&socket);
        let status = root.runner("alpha").wait().unwrap();
        assert!(!status.success() && status.code().is_some(), "{status}");
        assert_eq!(inode(&socket), prior);
    };
    let listener = UnixDatagram::bind(&socket).unwrap();
    refused();
    UnixDatagram::unbound().unwrap().connect(&socket).unwrap();
    drop(listener);
    fs::remove_file(&socket).unwrap();
    fs::write(&socket, b"unrelated").unwrap();
    refused();
    assert_eq!(fs::read(&socket).unwrap(), b"unrelated");
}
