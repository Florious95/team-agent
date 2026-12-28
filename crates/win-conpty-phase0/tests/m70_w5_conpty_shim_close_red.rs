//! M70 wave 5, RC-3275: what an accepted, an abandoned and a refused
//! `shutdown` each do to the ConPTY helper.
//!
//! Requests are raw frames on the real named pipe. `conpty-cli` compares
//! tokens itself and never sends a `shutdown` the helper would refuse, and it
//! always waits for the reply, so neither case can be reached through it.
//!
//! Each test runs its own `windows-shim.exe` on its own pipe name with real
//! `cmd.exe` workers, and looks only at replies, exit codes and processes.
//! Failures that start with "FIXTURE" are setup failures, not the defect.

#![cfg(windows)]

use std::fs::{File, OpenOptions};
use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use conpty_transport::{read_response, write_request, Op, ProtocolError, Request, Response};
use serde_json::json;

const HASH: &str = "m70w5redhash";
const TEAM: &str = "m70w5red";
const TOKEN: &str = "tok-right";
/// Longest wait for a reply, a helper start or a helper exit.
const LIMIT: Duration = Duration::from_secs(10);
/// How long to look for a pipe that should no longer be served.
const CLOSED_LOOK: Duration = Duration::from_secs(2);

fn unique_pipe() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(r"\\.\pipe\team-agent-m70w5red-{}-{n}", std::process::id())
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

fn process_exists(pid: u32) -> bool {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .expect("FIXTURE: run tasklist");
    assert!(out.status.success(), "FIXTURE: tasklist: {out:?}");
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

fn request(op: Op, token: &str) -> Request {
    Request::new("m70w5red", HASH, TEAM, token, op)
}

fn spawn_request(window: &str, token: &str) -> Request {
    request(Op::Spawn, token).with_payload(json!({
        "session": TEAM,
        "window": window,
        "argv": ["cmd.exe", "/K", "echo ready"],
        "cwd": ".",
    }))
}

/// One client connection. Dropping it closes the pipe handle.
struct Caller(File);

impl Caller {
    fn connect(pipe: &str, limit: Duration) -> Option<Self> {
        let mut file = None;
        wait_until(limit, || {
            file = OpenOptions::new().read(true).write(true).open(pipe).ok();
            file.is_some()
        });
        file.map(Self)
    }

    fn ask(&self, req: &Request) -> io::Result<Response> {
        let mut pipe = self.0.try_clone()?;
        let req = req.clone();
        let (tx, rx) = mpsc::channel();
        // A pipe read has no timeout, so it must not run on the test thread.
        std::thread::spawn(move || {
            let answer = write_request(&mut pipe, &req).and_then(|_| read_response(&mut pipe));
            drop(pipe);
            let _ = tx.send(answer);
        });
        rx.recv_timeout(LIMIT)
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
    }
}

/// One `windows-shim.exe` started by this test.
struct Shim {
    child: Child,
    pipe: String,
    token: &'static str,
}

impl Shim {
    fn start(pipe: &str, token: &'static str) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_windows-shim"))
            .args(["--workspace-hash", HASH, "--team", TEAM])
            .args(["--pipe-name", pipe])
            .env("TA_CONPTY_PIPE_TOKEN", token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("FIXTURE: start windows-shim.exe");
        let shim = Self {
            child,
            pipe: pipe.to_string(),
            token,
        };
        // On a shared pipe name another helper may answer first.
        let ready = wait_until(LIMIT, || {
            Caller::connect(pipe, LIMIT)
                .and_then(|c| c.ask(&request(Op::Hello, "PENDING")).ok())
                .is_some_and(|r| r.result["shim_pid"] == shim.child.id())
        });
        assert!(ready, "FIXTURE: the new helper never answered hello");
        shim
    }

    fn caller(&self) -> Caller {
        Caller::connect(&self.pipe, LIMIT).expect("FIXTURE: connect to the helper")
    }

    fn start_worker(&self, caller: &Caller, window: &str) -> u32 {
        let started = caller
            .ask(&spawn_request(window, self.token))
            .expect("FIXTURE: spawn got no reply");
        assert!(started.ok, "FIXTURE: spawn was refused: {started:?}");
        let pid = started.result["child_pid"]
            .as_u64()
            .expect("FIXTURE: spawn reported no pid") as u32;
        assert!(process_exists(pid), "FIXTURE: worker {pid} is not running");
        pid
    }

    fn running(&mut self) -> bool {
        self.child
            .try_wait()
            .expect("FIXTURE: query helper")
            .is_none()
    }

    /// The helper must leave by itself, with exit code 0.
    fn assert_exits_cleanly(&mut self, after: &str) {
        let gone = wait_until(LIMIT, || !self.running());
        assert!(
            gone,
            "helper {} is still running {LIMIT:?} after {after}",
            self.child.id()
        );
        let status = self.child.wait().expect("FIXTURE: collect helper status");
        assert_eq!(status.code(), Some(0), "helper exit code after {after}");
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            // Ends the workers this helper still holds before the helper goes.
            if let Some(caller) = Caller::connect(&self.pipe, CLOSED_LOOK) {
                let _ = caller.ask(&request(Op::Shutdown, self.token));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn shut_down(shim: &Shim, caller: &Caller, workers: u64) {
    let closed = caller
        .ask(&request(Op::Shutdown, shim.token))
        .expect("an accepted shutdown must be answered");
    assert!(closed.ok, "shutdown with the right token: {closed:?}");
    assert_eq!(closed.result["killed_count"], workers, "{closed:?}");
}

/// RED: every worker is gone once the reply arrives, then the helper exits 0.
#[test]
fn accepted_shutdown_ends_every_worker_then_the_helper_with_exit_code_0() {
    let mut shim = Shim::start(&unique_pipe(), TOKEN);
    let caller = shim.caller();
    let workers = [
        shim.start_worker(&caller, "w1"),
        shim.start_worker(&caller, "w2"),
    ];
    shut_down(&shim, &caller, 2);
    for pid in workers {
        assert!(!process_exists(pid), "worker {pid} outlived the reply");
    }
    drop(caller);
    shim.assert_exits_cleanly("an answered shutdown");
}

/// RED: the connection that carried `shutdown` gets no further answer.
#[test]
fn accepted_shutdown_answers_nothing_more_on_the_same_connection() {
    let shim = Shim::start(&unique_pipe(), TOKEN);
    let caller = shim.caller();
    shut_down(&shim, &caller, 0);
    let later = caller.ask(&request(Op::ListTargets, TOKEN));
    assert!(
        later.is_err(),
        "the closed helper answered the next request: {later:?}"
    );
}

/// RED: a closed helper serves neither `status` nor `quick-start` to new callers.
#[test]
fn accepted_shutdown_serves_no_new_connection() {
    let shim = Shim::start(&unique_pipe(), TOKEN);
    let caller = shim.caller();
    shut_down(&shim, &caller, 0);
    drop(caller);
    let answers: Vec<Response> = [
        request(Op::ListTargets, TOKEN),
        spawn_request("late", TOKEN),
    ]
    .iter()
    .filter_map(|req| Caller::connect(&shim.pipe, CLOSED_LOOK)?.ask(req).ok())
    .collect();
    assert!(
        answers.is_empty(),
        "the closed helper served new callers: {answers:?}"
    );
}

/// RED: after a close, a new helper on the same pipe name answers every call.
#[test]
fn new_helper_on_the_same_pipe_name_is_never_shadowed_by_the_closed_one() {
    let pipe = unique_pipe();
    let mut old = Shim::start(&pipe, "tok-old");
    let caller = old.caller();
    shut_down(&old, &caller, 0);
    drop(caller);
    // Not asserted here: a helper that stays is what the calls below expose.
    wait_until(CLOSED_LOOK, || !old.running());

    let new = Shim::start(&pipe, "tok-new");
    let refused: Vec<_> = (0..6)
        .map(|_| new.caller().ask(&request(Op::ListTargets, "tok-new")))
        .filter(|answer| !answer.as_ref().is_ok_and(|r| r.ok))
        .collect();
    assert!(
        refused.is_empty(),
        "{} of 6 calls with the new token failed: {refused:?}",
        refused.len()
    );
}

/// RED: a caller that leaves without its reply must not keep the helper alive.
#[test]
fn shutdown_from_a_caller_that_disconnects_first_still_ends_the_helper() {
    let mut shim = Shim::start(&unique_pipe(), TOKEN);
    let mut caller = shim.caller();
    let worker = shim.start_worker(&caller, "w1");
    write_request(&mut caller.0, &request(Op::Shutdown, TOKEN)).expect("FIXTURE: send shutdown");
    drop(caller);
    // Shows the helper accepted the request, so what follows is about its exit.
    assert!(
        wait_until(LIMIT, || !process_exists(worker)),
        "FIXTURE: shutdown was not accepted, worker {worker} still runs"
    );
    shim.assert_exits_cleanly("a shutdown whose caller had left");
}

/// Control: a refused `shutdown` ends nothing and the right caller is served.
fn assert_refused(bad: Request, expected: fn(&ProtocolError) -> bool) {
    let mut shim = Shim::start(&unique_pipe(), TOKEN);
    let caller = shim.caller();
    let worker = shim.start_worker(&caller, "w1");

    let answer = caller.ask(&bad).expect("a refusal must be answered");
    assert!(!answer.ok, "shutdown must be refused: {answer:?}");
    assert!(answer.error.as_ref().is_some_and(expected), "{answer:?}");
    drop(caller);
    std::thread::sleep(Duration::from_secs(1));

    assert!(shim.running(), "a refused shutdown ended the helper");
    assert!(process_exists(worker), "a refused shutdown ended a worker");
    let served = Caller::connect(&shim.pipe, LIMIT)
        .expect("the helper must accept the right caller")
        .ask(&request(Op::ListTargets, TOKEN))
        .expect("the helper must answer the right caller");
    assert!(served.ok, "{served:?}");
    let targets = served.result["targets"].as_array().expect("targets");
    assert_eq!(targets.len(), 1, "{served:?}");
    assert_eq!(targets[0]["child_pid"], worker, "{served:?}");
}

#[test]
fn control_shutdown_with_a_wrong_token_ends_nothing() {
    assert_refused(request(Op::Shutdown, "tok-wrong"), |e| {
        matches!(e, ProtocolError::PipeTokenMismatch { .. })
    });
}

#[test]
fn control_shutdown_for_another_team_ends_nothing() {
    let mut bad = request(Op::Shutdown, TOKEN);
    bad.team_key = "another-team".into();
    assert_refused(bad, |e| matches!(e, ProtocolError::ShimUnavailable { .. }));
}

#[test]
fn control_shutdown_for_another_workspace_ends_nothing() {
    let mut bad = request(Op::Shutdown, TOKEN);
    bad.workspace_hash = "another-workspace".into();
    assert_refused(bad, |e| matches!(e, ProtocolError::ShimUnavailable { .. }));
}

#[test]
fn control_shutdown_with_another_protocol_version_ends_nothing() {
    let mut bad = request(Op::Shutdown, TOKEN);
    bad.schema += 1;
    assert_refused(bad, |e| matches!(e, ProtocolError::SchemaSkew { .. }));
}
