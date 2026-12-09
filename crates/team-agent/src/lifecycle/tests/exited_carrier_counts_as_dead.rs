//! An exited process that is still waiting to be reaped by its parent (a
//! zombie) has exited. A pane process is a child of the tmux server, not of
//! this command, so this command can never reap it itself; stop verification
//! and carrier observation must still read it as gone.
//!
//! Contracts: L2 `backend:continuity/a-team-shutdown-signals-only-processes-whose-identity-it-can-prove`
//! (Dead, vanished roots, residual entries), L2
//! `cli:commands/shutdown-reports-ok-only-when-no-owned-session-process-or-file-remains`
//! and L2 `backend:terminal/a-teammates-pane-is-retired-only-when-its-recorded-carrier-is-proven-unprotected`.
#![cfg(unix)]

use crate::lifecycle::carrier::{observe, record, CarrierState};
use crate::lifecycle::reaper::{process_residuals, wait_for_processes_gone, ShutdownProtection};
use crate::platform::process_table::ProcessTable;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A parent process that never reaps its child, holding one child that has
/// exited: the child pid is a zombie whose parent is not this test process.
struct UnreapedExit {
    holder: Child,
    pid: u32,
    birth_while_alive: Option<String>,
}

impl UnreapedExit {
    fn new() -> Self {
        // The backgrounded child waits for one line on the holder's stdin (kept on
        // fd 3, because a non-interactive shell gives background jobs /dev/null),
        // then exits. The shell then replaces itself with `sleep`, which never
        // calls wait().
        let mut holder = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3<&0; (read -r _ <&3; exit 0) & echo $!; exec sleep 60")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("test setup: spawn the non-reaping parent");
        let mut line = String::new();
        BufReader::new(holder.stdout.take().expect("holder stdout"))
            .read_line(&mut line)
            .expect("test setup: read the child pid");
        let pid: u32 = line.trim().parse().expect("test setup: child pid");
        wait_until("the holder has replaced its shell with sleep", || {
            ps_field(holder.id(), "comm").is_some_and(|comm| comm.ends_with("sleep"))
        });
        let birth_while_alive = crate::lifecycle::carrier::birth_identity(pid);
        assert!(birth_while_alive.is_some(), "test setup: the child's birth must be readable while it is alive");
        {
            use std::io::Write;
            let stdin = holder.stdin.as_mut().expect("holder stdin");
            stdin.write_all(b"go\n").expect("test setup: release the child");
            stdin.flush().ok();
        }
        wait_until("the released child is a zombie of the non-reaping parent", || {
            ps_field(pid, "stat").is_some_and(|stat| stat.starts_with('Z'))
        });
        assert_eq!(
            ps_field(pid, "ppid").as_deref(),
            Some(holder.id().to_string().as_str()),
            "test setup: the zombie's parent must be the holder, not this test process"
        );
        Self { holder, pid, birth_while_alive }
    }

    fn running_row(&self) -> Value {
        let mut row = json!({
            "status": "running",
            "provider": "fake",
            "window": "worker",
            "spawned_at": chrono::Utc::now().to_rfc3339(),
        });
        record(row.as_object_mut().unwrap(), Some(self.pid));
        row["pane_birth_identity"] = json!(self.birth_while_alive);
        row
    }
}

impl Drop for UnreapedExit {
    fn drop(&mut self) {
        // Killing the holder re-parents the zombie to init, which reaps it.
        let _ = self.holder.kill();
        let _ = self.holder.wait();
    }
}

/// A live process this test owns and keeps alive.
struct LiveProcess(Child);

impl LiveProcess {
    fn new() -> Self {
        Self(
            Command::new("/bin/sleep")
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("test setup: spawn a live process"),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for LiveProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ps_field(pid: u32, field: &str) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "test setup timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn empty_table() -> ProcessTable {
    ProcessTable::sample_with(|| Ok((Vec::new(), 0)))
}

fn scratch_workspace(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ta-exited-carrier-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_root_that_exited_and_waits_unreaped_is_not_a_stop_residual() {
    let exited = UnreapedExit::new();
    let workspace = scratch_workspace("residual");
    let residuals = process_residuals(
        &workspace,
        Some("alpha"),
        &[exited.pid],
        &ShutdownProtection::default(),
        &empty_table(),
    );
    let _ = std::fs::remove_dir_all(&workspace);
    assert!(
        residuals.iter().all(|row| row["pid"] != json!(exited.pid)),
        "a recorded root that has exited and is waiting unreaped as a zombie (its parent is not this \
         command, as a pane process is a child of the tmux server) has vanished: it must never be \
         listed in residuals.processes, so it never makes the stop receipt failed; zombie pid {} \
         got residuals {residuals:?}",
        exited.pid
    );
}

#[test]
fn the_vanish_wait_ends_at_once_when_the_only_root_waits_unreaped() {
    let exited = UnreapedExit::new();
    let started = Instant::now();
    wait_for_processes_gone(&[exited.pid], Duration::from_secs(3));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "a root positively observed as an exited, unreaped zombie counts as vanished, so the wait \
         for roots to vanish must end without spending its bound; zombie pid {} kept the wait \
         running for {elapsed:?} of 3s",
        exited.pid
    );
}

#[test]
fn a_recorded_carrier_that_exited_and_waits_unreaped_reads_dead() {
    let exited = UnreapedExit::new();
    let row = exited.running_row();
    let observation = observe(&row, exited.pid);
    assert_eq!(
        observation.state,
        CarrierState::Dead,
        "a recorded carrier whose process is positively observed to have exited and to be waiting \
         unreaped as a zombie is Dead, not Unknown or Reused (its spawn is after the last boot); \
         observation: {}",
        observation.detail
    );
}

#[test]
fn a_live_root_still_counts_as_a_stop_residual() {
    let live = LiveProcess::new();
    let workspace = scratch_workspace("live-residual");
    let residuals = process_residuals(
        &workspace,
        Some("alpha"),
        &[live.pid()],
        &ShutdownProtection::default(),
        &empty_table(),
    );
    let _ = std::fs::remove_dir_all(&workspace);
    assert!(
        residuals.iter().any(|row| row["pid"] == json!(live.pid())),
        "a root that is still alive after the vanish wait stays a residual (only a positively \
         observed exit counts as vanished); live pid {} got residuals {residuals:?}",
        live.pid()
    );
}

#[test]
fn a_live_carrier_without_a_readable_recorded_birth_stays_unknown() {
    let live = LiveProcess::new();
    let row = json!({
        "status": "running",
        "provider": "fake",
        "window": "worker",
        "pane_pid": live.pid(),
        "pane_birth_identity": null,
        "spawned_at": chrono::Utc::now().to_rfc3339(),
    });
    let observation = observe(&row, live.pid());
    assert_eq!(
        observation.state,
        CarrierState::Unknown,
        "a live carrier whose exit is not positively observed and whose recorded birth is \
         unreadable stays Unknown (fail-closed); observation: {}",
        observation.detail
    );
}
