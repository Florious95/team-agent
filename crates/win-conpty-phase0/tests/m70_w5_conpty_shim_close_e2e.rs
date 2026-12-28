//! M70 wave 5, RC-3275: closing the standalone ConPTY helper must end it.
//!
//! Real Windows only. Every step runs the built `windows-shim.exe` and
//! `conpty-cli.exe` as separate processes over a real named pipe, with a real
//! `cmd.exe` in a real pseudo console:
//! `quick-start` -> `status` -> `shutdown` -> look at what is left.
//!
//! The checks use only what an operator can see: exit codes, printed JSON, the
//! process table, and whether the next command or the next start works.
//! Each test uses its own pipe name and stops only processes it started.

#![cfg(windows)]

use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

const SHIM: &str = env!("CARGO_BIN_EXE_windows-shim");
const CLI: &str = env!("CARGO_BIN_EXE_conpty-cli");
const TEAM: &str = "m70w5";
const HASH: &str = "m70w5hash";
/// How long a closed helper may take to go away.
const EXIT_LIMIT: Duration = Duration::from_secs(10);

fn unique_pipe() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(r"\\.\pipe\team-agent-m70w5-{}-{n}", std::process::id())
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn process_exists(pid: u64) -> bool {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .expect("run tasklist");
    assert!(out.status.success(), "tasklist must answer: {out:?}");
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

/// One `windows-shim.exe` started by this test.
struct Shim {
    child: Child,
    pipe: String,
    token: &'static str,
}

impl Shim {
    fn start(pipe: &str, token: &'static str) -> Self {
        let child = Command::new(SHIM)
            .args(["--workspace-hash", HASH, "--team", TEAM])
            .args(["--pipe-name", pipe])
            .env("TA_CONPTY_PIPE_TOKEN", token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start windows-shim.exe");
        Self {
            child,
            pipe: pipe.to_string(),
            token,
        }
    }

    fn pid(&self) -> u64 {
        u64::from(self.child.id())
    }

    fn exited(&mut self) -> bool {
        self.child.try_wait().expect("query the helper").is_some()
    }

    /// Run one `conpty-cli.exe` command against this helper, at most 20 s.
    fn cli(&self, command: &str, extra: &[&str]) -> Output {
        let mut child = Command::new(CLI)
            .arg(command)
            .args(["--pipe", &self.pipe, "--workspace-hash", HASH])
            .args(["--team", TEAM, "--pipe-token", self.token, "--json"])
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start conpty-cli.exe");
        if !wait_until(Duration::from_secs(20), || {
            child.try_wait().expect("query conpty-cli").is_some()
        }) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("conpty-cli {command} did not finish within 20 s");
        }
        child.wait_with_output().expect("collect conpty-cli output")
    }

    fn ok(&self, command: &str, extra: &[&str]) -> Value {
        let out = self.cli(command, extra);
        let value = json(&out);
        assert!(
            out.status.success() && value["ok"] == true,
            "{command} must succeed: {}",
            describe(&out)
        );
        value
    }

    fn wait_ready(&self) {
        let ready = wait_until(Duration::from_secs(10), || {
            self.cli("status", &[]).status.success()
        });
        assert!(ready, "FIXTURE: the helper never became ready");
    }

    /// Start one worker and return its process id.
    fn start_worker(&self) -> u64 {
        let started = self.ok("quick-start", &["--argv", "cmd.exe", "/K", "echo ready"]);
        let pid = started["result"]["child_pid"]
            .as_u64()
            .unwrap_or_else(|| panic!("FIXTURE: no worker pid: {started}"));
        assert!(process_exists(pid), "FIXTURE: worker {pid} is not running");
        pid
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            // Ends any worker still held by this helper before the helper goes.
            let _ = Command::new(CLI)
                .args(["shutdown", "--pipe", &self.pipe])
                .args(["--workspace-hash", HASH, "--team", TEAM])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
}

fn describe(out: &Output) -> String {
    format!(
        "exit={:?} stdout={} stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim(),
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// Control: the reported success is true for the worker itself.
#[test]
fn control_shutdown_reports_and_ends_the_worker() {
    let shim = Shim::start(&unique_pipe(), "tok-control");
    shim.wait_ready();
    let worker = shim.start_worker();
    let status = shim.ok("status", &[]);
    assert_eq!(status["shim_pid"].as_u64(), Some(shim.pid()), "{status}");
    assert_eq!(status["targets"].as_array().map(Vec::len), Some(1));

    let closed = shim.ok("shutdown", &[]);
    assert_eq!(closed["result"]["killed_count"], 1, "{closed}");
    assert!(
        wait_until(EXIT_LIMIT, || !process_exists(worker)),
        "worker {worker} is still running after shutdown"
    );
}

/// RED: `shutdown` answers success, so the helper process must end by itself.
#[test]
fn shutdown_ends_the_helper_process() {
    let mut shim = Shim::start(&unique_pipe(), "tok-exit");
    shim.wait_ready();
    shim.start_worker();
    let closed = shim.ok("shutdown", &[]);

    let gone = wait_until(EXIT_LIMIT, || shim.exited());
    let later = if gone {
        String::from("not asked")
    } else {
        describe(&shim.cli("status", &[]))
    };
    assert!(
        gone,
        "helper pid {} is still running {EXIT_LIMIT:?} after shutdown answered {closed}; \
         a later status: {later}",
        shim.pid()
    );
}

/// RED: a closed helper must not start new workers.
#[test]
fn shutdown_helper_starts_no_new_worker() {
    let shim = Shim::start(&unique_pipe(), "tok-reuse");
    shim.wait_ready();
    shim.start_worker();
    shim.ok("shutdown", &[]);
    std::thread::sleep(Duration::from_secs(1));

    let again = shim.cli("quick-start", &["--argv", "cmd.exe", "/K", "echo late"]);
    let late = json(&again);
    let pid = late["result"]["child_pid"].as_u64();
    let running = pid.is_some_and(process_exists);
    assert!(
        late["ok"] != true && !running,
        "the closed helper started worker {pid:?} (running: {running}): {}",
        describe(&again)
    );
}

/// RED: closing and starting again on the same pipe name must reach the new
/// helper. The pipe name is fixed per workspace and team, and every start uses
/// a new token, so a leftover helper answers with the wrong one.
#[test]
fn start_after_shutdown_reaches_the_new_helper() {
    let pipe = unique_pipe();
    let old = Shim::start(&pipe, "tok-old");
    old.wait_ready();
    old.ok("shutdown", &[]);
    std::thread::sleep(Duration::from_secs(1));

    let new = Shim::start(&pipe, "tok-new");
    std::thread::sleep(Duration::from_secs(1));
    let answers: Vec<Output> = (0..6).map(|_| new.cli("status", &[])).collect();
    let wrong: Vec<String> = answers
        .iter()
        .filter(|out| json(out)["shim_pid"].as_u64() != Some(new.pid()))
        .map(describe)
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} status calls did not reach the new helper {} (old {}): {wrong:#?}",
        wrong.len(),
        answers.len(),
        new.pid(),
        old.pid()
    );
}
