//! T6 Slice 2 — behavioral RED contract for identity-proven reaping (DEV-PLAN
//! `.team/artifacts/t6-slice2/DEV-PLAN.md` §2.5, §4.2 D1/D2, §7.1 R7–R8).
//!
//! Real processes, the real CLI (`doctor --gate orphans --fix --confirm`,
//! `doctor --cleanup-orphans --confirm`) and the public legacy-coordinator API.
//! Each CLI run gets a cleared environment with a private HOME, TMPDIR,
//! TMUX_TMPDIR and TEAM_AGENT_TEST_TMP. Every fixture process is owned by
//! `proc_guard::FixtureGroup` and carries the private case root in its argv.
//!
//! A "legacy coordinator impostor" is a live process whose kernel argv proves
//! `<dir>/team-agent coordinator --workspace <ws>`. It is built with `arg0`, so
//! no team-agent daemon is started.
//!
//! RED at 2998f6a4f:
//! - R7a/R7b: a recorded PID now occupied by an innocent process is killed, because
//!   `terminate_pid_tree` performs no identity check.
//! - R7c: the PID branch writes no pre-call audit.
//! - R8a: legacy retirement writes no pre-call audit.
//!
//! GREEN guards: R7d (foreign workspace is never touched), R8b (NotOwned is never signalled).
#![cfg(any(target_os = "macos", target_os = "linux"))]

#[allow(dead_code)]
#[path = "support/proc_guard.rs"]
mod proc_guard;

use proc_guard::FixtureGroup;
use serde_json::Value;
use std::io::BufRead;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Doctor scans the whole host process table; serialize this binary's cases.
static SERIAL: Mutex<()> = Mutex::new(());
const TTL: Duration = Duration::from_secs(110);

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Case {
    root: PathBuf,
}

impl Case {
    fn new(tag: &str) -> Self {
        let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .canonicalize()
            .expect("canonical test tmp");
        let root = (0..100)
            .find_map(|i| {
                let path = base.join(format!("t6s2r-{}-{tag}-{i}", std::process::id()));
                std::fs::create_dir(&path).ok().map(|()| path)
            })
            .expect("private case root");
        for dir in ["tmp", "home", "tm", "bin"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { root }
    }

    fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// A doctor-recognized ephemeral workspace directly under the CLI's TMPDIR.
    fn ephemeral_workspace(&self, tag: &str) -> PathBuf {
        let ws = self.tmp().join(format!("ta_doctor_comms_orphans-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
        ws.canonicalize().unwrap()
    }

    fn plain_workspace(&self, tag: &str) -> PathBuf {
        let ws = self.root.join(format!("ws-{tag}"));
        std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
        ws.canonicalize().unwrap()
    }

    fn cli(&self, ws: &Path, args: &[&str]) -> CliRun {
        let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args(args)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LANG", "C")
            .env("TMPDIR", self.tmp())
            .env("TMUX_TMPDIR", self.root.join("tm"))
            .env("TEAM_AGENT_TEST_TMP", self.tmp())
            .current_dir(ws)
            .stdin(Stdio::null())
            .output()
            .expect("run team-agent");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let json = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
        CliRun { code: output.status.code(), stdout, stderr, json }
    }

    /// `sleep` whose argv[0] carries the case root (owned-group marker), and no
    /// team-agent, coordinator or `--workspace` token.
    fn innocent(&self, tag: &str) -> FixtureGroup {
        FixtureGroup::spawn(
            Command::new("sleep").arg0(self.root.join(format!("innocent-{tag}"))).arg("100"),
            &self.root,
            TTL,
        )
    }

    /// Live `cat` whose argv reads `<root>/bin/team-agent -- - coordinator --workspace <ws>`.
    /// `--` stops GNU getopt from permuting `--workspace` into an option on Linux.
    fn impostor(&self, ws: &Path) -> FixtureGroup {
        FixtureGroup::spawn(
            Command::new("cat")
                .arg0(self.root.join("bin/team-agent"))
                .args(["--", "-"])
                .arg("coordinator")
                .arg("--workspace")
                .arg(ws)
                .stdout(Stdio::null()),
            &self.root,
            TTL,
        )
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct CliRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    json: Value,
}

impl CliRun {
    fn context(&self) -> String {
        format!("exit={:?}\nstdout={}\nstderr={}", self.code, self.stdout.trim(), self.stderr.trim())
    }
    fn rows(&self, key: &str) -> Vec<Value> {
        self.json[key].as_array().cloned().unwrap_or_default()
    }
    fn row_for(&self, key: &str, pid: u32) -> Option<Value> {
        self.rows(key).into_iter().find(|row| row["pid"].as_u64() == Some(u64::from(pid)))
    }
}

/// Exited (or already reaped by the in-process code under test) counts as dead.
fn child_alive(child: &mut FixtureGroup) -> bool {
    matches!(child.try_wait(), Ok(None))
}

fn wait_child_exit(child: &mut FixtureGroup, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if !child_alive(child) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Liveness of a non-child pid: signal 0 succeeds and the process is not a zombie.
fn pid_alive(pid: u32) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .map(|out| {
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !stat.is_empty() && !stat.starts_with('Z')
        })
        .unwrap_or(true)
}

fn write_pid_file(ws: &Path, pid: u32) {
    std::fs::write(ws.join(".team/runtime/coordinator.pid"), pid.to_string()).unwrap();
}

fn events(ws: &Path) -> Vec<Value> {
    std::fs::read_to_string(ws.join(".team/logs/events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn signal_audits(ws: &Path, caller: &str, pid: u32) -> Vec<Value> {
    let pid = pid.to_string();
    events(ws)
        .into_iter()
        .filter(|event| event["event"] == "transport.pre_kill_audit" && event["caller"] == caller)
        .filter(|event| {
            event["targets"]
                .as_array()
                .is_some_and(|targets| targets.iter().any(|target| target.as_str() == Some(pid.as_str())))
        })
        .collect()
}

fn audit_context(ws: &Path) -> String {
    let lines: Vec<String> = events(ws)
        .into_iter()
        .filter(|event| event["event"] == "transport.pre_kill_audit")
        .map(|event| event.to_string())
        .collect();
    format!("pre_kill_audit events in {}: {lines:#?}", ws.join(".team/logs/events.jsonl").display())
}

// ───────────────────────────── R7 — doctor orphan PID cleanup (D1) ─────────────────────────────

fn assert_reused_pid_survives(run: &CliRun, innocent: &mut FixtureGroup, pid: u32, verb: &str) {
    let alive = child_alive(innocent);
    assert!(
        alive,
        "D1 RED: `{verb}` killed pid {pid}. The recorded coordinator.pid is now held by an innocent `sleep` \
         whose argv has no team-agent / coordinator / --workspace token. Re-prove identity at signal time \
         (DEV-PLAN §2.5 doctor binding) and report the row as skipped instead of signalling it.\n{}",
        run.context()
    );
    assert!(
        run.row_for("killed", pid).is_none(),
        "D1: the reused pid {pid} must not be reported as killed\n{}",
        run.context()
    );
    let failed = run.row_for("failed", pid);
    assert!(
        failed.as_ref().is_some_and(|row| row["action"] == "skipped"),
        "D1: the unprovable pid {pid} must appear in `failed` with action \"skipped\" (got {failed:?})\n{}",
        run.context()
    );
    assert_eq!(run.json["ok"], false, "D1: an unresolved orphan keeps ok=false\n{}", run.context());
}

#[test]
fn r7a_gate_fix_confirm_never_kills_a_reused_coordinator_pid() {
    let _serial = serial();
    let case = Case::new("r7a");
    let ws = case.ephemeral_workspace("r7a");
    let mut innocent = case.innocent("r7a");
    let pid = innocent.id();
    write_pid_file(&ws, pid);
    let run = case.cli(&ws, &["doctor", "--workspace", ws.to_str().unwrap(), "--gate", "orphans", "--fix", "--confirm", "--json"]);
    assert_reused_pid_survives(&run, &mut innocent, pid, "doctor --gate orphans --fix --confirm");
    assert_eq!(run.json["status"], "failed", "D1: gate status stays failed while the orphan is unresolved\n{}", run.context());
    assert!(signal_audits(&ws, "doctor.orphans.pid", pid).is_empty(), "D1: no signal audit may name an unprovable target\n{}", audit_context(&ws));
}

#[test]
fn r7b_cleanup_orphans_confirm_never_kills_a_reused_coordinator_pid() {
    let _serial = serial();
    let case = Case::new("r7b");
    let ws = case.ephemeral_workspace("r7b");
    let mut innocent = case.innocent("r7b");
    let pid = innocent.id();
    write_pid_file(&ws, pid);
    let run = case.cli(&ws, &["doctor", "--workspace", ws.to_str().unwrap(), "--cleanup-orphans", "--confirm", "--json"]);
    assert_reused_pid_survives(&run, &mut innocent, pid, "doctor --cleanup-orphans --confirm");
}

#[test]
fn r7c_verified_orphan_is_killed_after_a_pre_call_audit() {
    let _serial = serial();
    let case = Case::new("r7c");
    let ws = case.ephemeral_workspace("r7c");
    let mut impostor = case.impostor(&ws);
    let pid = impostor.id();
    write_pid_file(&ws, pid);
    let run = case.cli(&ws, &["doctor", "--workspace", ws.to_str().unwrap(), "--gate", "orphans", "--fix", "--confirm", "--json"]);
    assert!(
        wait_child_exit(&mut impostor, Duration::from_secs(2)),
        "positive control: a provable legacy coordinator orphan (argv `team-agent coordinator --workspace <ws>`) \
         must still be terminated by --fix --confirm\n{}",
        run.context()
    );
    assert!(run.row_for("killed", pid).is_some(), "positive control: pid {pid} must be reported as killed\n{}", run.context());
    let audits = signal_audits(&ws, "doctor.orphans.pid", pid);
    assert!(
        !audits.is_empty(),
        "D1 RED: the doctor PID branch must write `transport.pre_kill_audit` with caller \"doctor.orphans.pid\" and \
         targets containing \"{pid}\" to <ws>/.team/logs/events.jsonl before signalling (kill_audit::pre_signal_audit)\n{}\n{}",
        audit_context(&ws),
        run.context()
    );
    let audit = &audits[0];
    for (key, expected) in [("phase", "pre_call"), ("action", "signal-pid")] {
        assert_eq!(audit[key], expected, "audit payload key `{key}`: {audit}");
    }
    assert_eq!(audit["workspace"].as_str().map(Path::new), Some(ws.as_path()), "audit workspace: {audit}");
}

#[test]
fn r7d_foreign_workspace_coordinator_is_reported_and_never_touched() {
    let _serial = serial();
    let case = Case::new("r7d");
    let ws = case.ephemeral_workspace("r7d");
    let foreign = case.ephemeral_workspace("r7d-foreign");
    let mut impostor = case.impostor(&foreign);
    let pid = impostor.id();
    let run = case.cli(&ws, &["doctor", "--workspace", ws.to_str().unwrap(), "--gate", "orphans", "--fix", "--confirm", "--json"]);
    assert!(child_alive(&mut impostor), "a foreign-workspace coordinator must never be signalled\n{}", run.context());
    let ignored = run.row_for("ignored_foreign", pid);
    assert!(
        ignored.as_ref().is_some_and(|row| row["action"] == "none" && row["reason"] == "foreign_workspace"),
        "foreign row must be reported under ignored_foreign with action none (got {ignored:?})\n{}",
        run.context()
    );
    assert!(run.row_for("killed", pid).is_none() && run.row_for("failed", pid).is_none(), "{}", run.context());
    assert!(signal_audits(&ws, "doctor.orphans.pid", pid).is_empty(), "{}", audit_context(&ws));
}

// ───────────────────────────── R8 — legacy coordinator retirement (D2) ─────────────────────────────

fn record_legacy_metadata(ws: &Path, pid: u32) {
    let scope = team_agent::coordinator::WorkspacePath::new(ws.to_path_buf());
    team_agent::coordinator::write_coordinator_metadata(
        &scope,
        team_agent::coordinator::Pid::new(pid),
        team_agent::coordinator::MetadataSource::Boot,
    )
    .unwrap();
    std::fs::write(team_agent::coordinator::coordinator_pid_path(&scope), pid.to_string()).unwrap();
}

#[test]
fn r8a_retirement_audits_and_signals_only_the_verified_coordinator() {
    let _serial = serial();
    let case = Case::new("r8a");
    let ws = case.plain_workspace("r8a");
    // bash: argv `<root>/bin/team-agent -c <script> coordinator --workspace <ws>`;
    // its forked `sleep` child carries no coordinator identity. The child reports its
    // own PID before exec; bash waits on it inside the fixture's process group.
    let mut impostor = FixtureGroup::spawn(
        Command::new("/bin/bash")
            .arg0(case.root.join("bin/team-agent"))
            .args(["-c", "sh -c 'echo $$; exec sleep 100' & wait $!", "coordinator", "--workspace"])
            .arg(&ws)
            .stdout(Stdio::piped()),
        &case.root,
        TTL,
    );
    let pid = impostor.id();
    let mut line = String::new();
    std::io::BufReader::new(impostor.stdout.take().expect("impostor stdout")).read_line(&mut line).unwrap();
    let child: u32 = line.trim().parse().expect("impostor child pid");
    record_legacy_metadata(&ws, pid);

    let retired = team_agent::coordinator::retire_legacy_coordinator(&ws);
    assert_eq!(retired, Ok(true), "a verified, metadata-matching legacy coordinator must be retired");
    assert!(wait_child_exit(&mut impostor, Duration::from_secs(1)), "the verified legacy coordinator {pid} must be gone");
    assert!(pid_alive(child), "its non-coordinator child {child} has no ownership proof and must survive");
    assert!(!ws.join(".team/runtime/coordinator.pid").exists() && !ws.join(".team/runtime/coordinator.json").exists(),
        "retirement removes the legacy pid/meta files");
    let audits = signal_audits(&ws, "coordinator.retire", pid);
    assert!(
        !audits.is_empty(),
        "D2 RED: legacy retirement must write `transport.pre_kill_audit` with caller \"coordinator.retire\" and targets \
         containing \"{pid}\" before signalling (kill_audit::pre_signal_audit)\n{}",
        audit_context(&ws)
    );
    assert!(
        signal_audits(&ws, "coordinator.retire", child).is_empty(),
        "the unproven child {child} must not be an audit/signal target\n{}",
        audit_context(&ws)
    );
    unsafe { libc::kill(child as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn r8b_not_owned_legacy_pid_is_never_signalled() {
    let _serial = serial();
    let case = Case::new("r8b");
    let ws = case.plain_workspace("r8b");
    let mut innocent = case.innocent("r8b");
    let pid = innocent.id();
    record_legacy_metadata(&ws, pid);
    let pid_file = ws.join(".team/runtime/coordinator.pid");
    let meta_file = ws.join(".team/runtime/coordinator.json");
    let (pid_before, meta_before) = (std::fs::read(&pid_file).unwrap(), std::fs::read(&meta_file).unwrap());

    assert_eq!(team_agent::coordinator::retire_legacy_coordinator_for_status(&ws), Ok(false));
    assert!(child_alive(&mut innocent), "status retirement must never signal a NotOwned pid");
    assert_eq!(std::fs::read(&pid_file).unwrap(), pid_before, "status never edits stale PID metadata");
    assert_eq!(std::fs::read(&meta_file).unwrap(), meta_before, "status never edits stale PID metadata");

    assert_eq!(team_agent::coordinator::retire_legacy_coordinator(&ws), Ok(false));
    assert!(child_alive(&mut innocent), "mutating retirement must never signal a NotOwned pid");
    assert!(!pid_file.exists() && !meta_file.exists(), "mutating retirement drops unchanged stale files");
    assert!(signal_audits(&ws, "coordinator.retire", pid).is_empty(), "{}", audit_context(&ws));
}
