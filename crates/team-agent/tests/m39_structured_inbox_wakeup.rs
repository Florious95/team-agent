//! M39 · backend:delivery/structured-inbox-wakeup, backend:leader/structured-leader-host and
//! backend:terminal/structured-channel, for a Codex leader kept by `--host process` (no tmux).
//!
//! A scripted `codex` (tests/fixtures/m39/fake_codex.py, modelled on STAGE1_CODEX_PROBE.md)
//! stands in for codex 0.179.0 over stdio. It starts the Team MCP server it is given and
//! handshakes with it. Contract checks:
//! - a teammate message is stored first, then submitted exactly once with `thread/queue/add`
//!   on the bound thread after an `experimentalApi` initialize; never `turn/start`,
//!   `turn/steer` or `thread/inject_items`, whether the thread is idle or busy;
//! - duplicates and mailbox-only sends submit nothing; no tmux is ever used;
//! - a GUI that never reads, then disconnects, blocks neither delivery nor the host;
//! - the host's stdout carries only protocol frames.
//!
//! Launch spelling is from the sealed L2; receipt detail field names await CORE_API_CONTRACT.md,
//! so only `stored`, `duplicate` and `live` are asserted.
#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "support/proc_guard.rs"]
mod proc_guard;

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const FAKE: &str = include_str!("fixtures/m39/fake_codex.py");
const TMUX_RECORDER: &str =
    "#!/bin/sh\nprintf 'tmux %s\\n' \"$*\" >> \"$(dirname \"$0\")/tmux.log\"\nexit 1\n";

fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([
            "/usr/bin".into(),
            "/usr/local/bin".into(),
            "/opt/homebrew/bin".into(),
        ])
        .map(|dir| dir.join("python3"))
        .find(|p| p.is_file())
        .expect("python3 for the scripted codex")
}

struct Leader {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    host: Option<proc_guard::FixtureGroup>,
    /// A stalled GUI keeps its read end open and never reads it.
    stalled: Option<std::process::ChildStdout>,
}

impl Drop for Leader {
    fn drop(&mut self) {
        self.host.take();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Leader {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/m39w-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["w", "h", "b", "t", "codex-home"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let ws = root.join("w").canonicalize().unwrap();
        let bin = root.join("b");
        let fake = format!("#!{} -I\n{FAKE}", python().display());
        for (name, body) in [("codex", fake.as_str()), ("tmux", TMUX_RECORDER)] {
            fs::write(bin.join(name), body).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            home: root.join("h"),
            bin,
            ws,
            root,
            host: None,
            stalled: None,
        }
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()),
            )
            .env("TMPDIR", self.root.join("t"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("t"))
            .env("CODEX_HOME", self.root.join("codex-home"))
            .current_dir(&self.ws);
        command
    }

    /// The GUI: a parent holding the host's stdio. `read_stdout=false` models a stalled GUI.
    fn launch(&mut self, gui_reads: bool) -> Option<std::process::ChildStdout> {
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_team-agent")));
        command
            .args(["codex", "--mode", "app-server", "--host", "process"])
            .stdout(Stdio::piped())
            .stderr(fs::File::create(self.root.join("host.stderr")).unwrap());
        let mut host =
            proc_guard::FixtureGroup::spawn(&mut command, &self.root, Duration::from_secs(110));
        let stdout = host.stdout.take();
        self.host = Some(host);
        if gui_reads {
            stdout
        } else {
            self.stalled = stdout;
            None
        }
    }

    fn log(&self) -> Vec<Value> {
        fs::read_to_string(self.bin.join("codex.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn frames(&self, method: &str) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter_map(|e| e.get("frame").cloned())
            .filter(|f| f["method"] == method)
            .collect()
    }

    fn diagnostics(&self) -> String {
        format!(
            "host stderr: {}\ncodex log: {:?}\nstate: {}",
            fs::read_to_string(self.root.join("host.stderr")).unwrap_or_default(),
            self.log()
                .iter()
                .map(|e| e
                    .get("frame")
                    .and_then(|f| f.get("method"))
                    .cloned()
                    .or_else(|| e.get("argv").cloned())
                    .or_else(|| e.get("mcp").cloned()))
                .collect::<Vec<_>>(),
            fs::read_to_string(self.ws.join(".team/runtime/state.json")).unwrap_or_default()
        )
    }

    fn host_alive(&mut self) -> bool {
        self.host
            .as_mut()
            .is_some_and(|h| h.try_wait().unwrap().is_none())
    }

    /// Ready = the native thread exists, the Team MCP handshake happened in its subtree,
    /// and the team publishes an attached leader receiver.
    fn wait_ready(&mut self) {
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end {
            if !self.host_alive() {
                panic!(
                    "the process host exited before readiness\n{}",
                    self.diagnostics()
                );
            }
            let thread = self.frames("thread/start").first().cloned();
            let handshake = self
                .log()
                .iter()
                .any(|e| e.get("mcp").is_some() && e["initialized"] == true);
            let attached = fs::read(self.ws.join(".team/runtime/state.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|s| {
                    s["teams"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .any(|(_, t)| t["leader_receiver"]["status"] == "attached")
                });
            if thread.is_some() && handshake && attached {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "no ready structured leader within 30s\n{}",
            self.diagnostics()
        );
    }

    fn send(&self, args: &[&str]) -> (Output, Value) {
        let out = self
            .command(Path::new(env!("CARGO_BIN_EXE_team-agent")))
            .args(["send", "--to-leader", "--json"])
            .args(args)
            .output()
            .unwrap();
        let value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| json!({
            "stdout": String::from_utf8_lossy(&out.stdout), "stderr": String::from_utf8_lossy(&out.stderr)}));
        (out, value)
    }

    fn wait_queue_adds(&self, count: usize, within: Duration) -> Vec<Value> {
        let end = Instant::now() + within;
        loop {
            let adds = self.frames("thread/queue/add");
            if adds.len() >= count || Instant::now() > end {
                return adds;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn forbidden_frames(&self) -> Vec<String> {
        ["turn/start", "turn/steer", "thread/inject_items"]
            .iter()
            .filter(|m| !self.frames(m).is_empty())
            .map(|m| m.to_string())
            .collect()
    }

    fn tmux_calls(&self) -> String {
        fs::read_to_string(self.bin.join("tmux.log")).unwrap_or_default()
    }
}

fn text(add: &Value) -> String {
    add["params"]["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_teammate_message_is_queued_once_on_the_bound_thread_idle_or_busy() {
    let mut leader = Leader::new("queue");
    let _gui = leader.launch(true);
    leader.wait_ready();
    let init = leader.frames("initialize");
    assert!(
        init.iter()
            .all(|f| f["params"]["capabilities"]["experimentalApi"] == true),
        "thread/queue/add needs an experimentalApi initialize: {init:?}"
    );
    let started = leader.frames("thread/start");
    assert_eq!(
        started.len(),
        1,
        "one native thread per generation: {started:?}"
    );

    let (_, idle) = leader.send(&["--message-id", "m39-idle", "M39_IDLE_MARK"]);
    assert_eq!(idle["stored"], true, "stored before any submission: {idle}");
    let adds = leader.wait_queue_adds(1, Duration::from_secs(10));
    assert_eq!(
        adds.len(),
        1,
        "exactly one queue/add; receipt={idle}\n{}",
        leader.diagnostics()
    );
    assert!(
        text(&adds[0]).contains("M39_IDLE_MARK") || text(&adds[0]).contains("m39-idle"),
        "the submission carries the inbox reference: {}",
        adds[0]
    );

    let (_, again) = leader.send(&["--message-id", "m39-idle", "M39_IDLE_MARK"]);
    assert_eq!(again["duplicate"], true, "{again}");
    let (_, mailbox) = leader.send(&["--mailbox", "M39_MAILBOX_ONLY"]);
    assert_eq!(mailbox["stored"], true, "{mailbox}");
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        leader.frames("thread/queue/add").len(),
        1,
        "duplicate and mailbox-only submit nothing"
    );

    fs::write(leader.bin.join("busy"), "").unwrap();
    let (_, busy) = leader.send(&["--message-id", "m39-busy", "M39_BUSY_MARK"]);
    let adds = leader.wait_queue_adds(2, Duration::from_secs(10));
    assert_eq!(
        adds.len(),
        2,
        "busy still follows up through the queue; receipt={busy}"
    );
    assert!(text(&adds[1]).contains("M39_BUSY_MARK") || text(&adds[1]).contains("m39-busy"));
    assert_eq!(
        adds[0]["params"]["threadId"], adds[1]["params"]["threadId"],
        "same bound thread"
    );
    assert!(
        leader.forbidden_frames().is_empty(),
        "never steer, start or rewrite history: {:?}",
        leader.forbidden_frames()
    );
    assert!(
        leader.tmux_calls().is_empty(),
        "a process host uses no tmux: {}",
        leader.tmux_calls()
    );
}

#[test]
fn a_stalled_then_departed_gui_blocks_neither_delivery_nor_the_host() {
    let mut leader = Leader::new("slowgui");
    // Each turn floods 8 MiB of deltas toward a GUI that never reads its stdout.
    fs::write(leader.bin.join("flood"), (8 * 1024 * 1024).to_string()).unwrap();
    leader.launch(false);
    leader.wait_ready();
    for (i, mark) in ["M39_SLOW_1", "M39_SLOW_2"].iter().enumerate() {
        let started = Instant::now();
        let (_, receipt) = leader.send(&["--message-id", &format!("m39-slow-{i}"), mark]);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "send is bounded by a stalled GUI: {receipt}"
        );
        let adds = leader.wait_queue_adds(i + 1, Duration::from_secs(10));
        assert_eq!(
            adds.len(),
            i + 1,
            "delivery does not wait on the GUI; receipt={receipt}\n{}",
            leader.diagnostics()
        );
        assert!(leader.host_alive(), "a slow GUI never stops the host");
    }
    // The GUI goes away entirely: closing its pipes disconnects, it does not stop the host.
    if let Some(host) = leader.host.as_mut() {
        host.stdin.take();
    }
    leader.stalled.take();
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        leader.host_alive(),
        "a departed GUI is a disconnect, not a stop\n{}",
        leader.diagnostics()
    );
    let (_, receipt) = leader.send(&["--message-id", "m39-after-gui", "M39_AFTER_GUI"]);
    assert_eq!(
        leader.wait_queue_adds(3, Duration::from_secs(10)).len(),
        3,
        "{receipt}"
    );
}

#[test]
fn the_host_stdout_carries_only_protocol_frames() {
    let mut leader = Leader::new("stdout");
    let stdout = leader.launch(true).expect("GUI pipe");
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&lines);
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            sink.lock().unwrap().push(line);
        }
    });
    leader.wait_ready();
    let (_, receipt) = leader.send(&["--message-id", "m39-stdout", "M39_STDOUT_MARK"]);
    leader.wait_queue_adds(1, Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(500));
    for line in lines.lock().unwrap().iter() {
        let frame: Value = serde_json::from_str(line).unwrap_or_else(|_| {
            panic!("non-JSON on the GUI channel: {line:?} (receipt {receipt})")
        });
        assert!(
            frame.get("method").is_some() || frame.get("id").is_some(),
            "only protocol frames, never summaries or acknowledgements: {line}"
        );
    }
}

#[test]
fn a_refused_queue_is_reported_and_never_rerouted() {
    let mut leader = Leader::new("noqueue");
    let _gui = leader.launch(true);
    leader.wait_ready();
    fs::write(leader.bin.join("noqueue"), "").unwrap();
    let (_, receipt) = leader.send(&["--message-id", "m39-noqueue", "M39_NOQUEUE_MARK"]);
    assert_eq!(
        receipt["stored"], true,
        "the record stays in the inbox: {receipt}"
    );
    assert_ne!(
        receipt["live"], true,
        "a refused submission is not a delivery: {receipt}"
    );
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        leader.forbidden_frames().is_empty(),
        "no fallback to steering: {:?}",
        leader.forbidden_frames()
    );
    assert!(
        leader.tmux_calls().is_empty(),
        "no pane fallback: {}",
        leader.tmux_calls()
    );
    assert!(
        !leader
            .log()
            .iter()
            .any(|e| e["argv"].get(0) == Some(&json!("queue"))),
        "no silent switch to `codex queue`\n{}",
        leader.diagnostics()
    );
}

#[test]
fn an_unanswered_approval_is_refused_within_a_bound_and_never_approved() {
    let mut leader = Leader::new("approval");
    let _gui = leader.launch(true); // the GUI reads but never answers
    leader.wait_ready();
    fs::write(leader.bin.join("approval"), "").unwrap();
    leader.send(&["--message-id", "m39-approval", "M39_APPROVAL_MARK"]);
    let end = Instant::now() + Duration::from_secs(60);
    let reply = loop {
        let found = leader
            .log()
            .into_iter()
            .filter_map(|e| e.get("frame").cloned())
            .find(|f| f["id"] == 900 && f.get("method").is_none());
        if found.is_some() || Instant::now() > end {
            break found;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let reply = reply.unwrap_or_else(|| {
        panic!(
            "no bounded answer to the approval\n{}",
            leader.diagnostics()
        )
    });
    assert_ne!(
        reply["result"]["decision"], "accept",
        "never auto-approve: {reply}"
    );
    assert_ne!(
        reply["result"]["decision"], "acceptForSession",
        "never auto-approve: {reply}"
    );
}

#[test]
fn a_shell_outside_the_native_subtree_cannot_operate_the_team() {
    let mut leader = Leader::new("foreign");
    let _gui = leader.launch(true);
    leader.wait_ready();
    let before = fs::read(leader.ws.join(".team/runtime/state.json")).unwrap();
    // This test process shares the workspace and the GUI's parent, not the native subtree.
    for args in [
        vec!["stop", "--json"],
        vec![
            "start",
            "w2",
            "--provider",
            "pi_tui",
            "--model",
            "fixture/model",
            "--json",
        ],
    ] {
        let out = leader
            .command(Path::new(env!("CARGO_BIN_EXE_team-agent")))
            .args(&args)
            .output()
            .unwrap();
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        assert!(
            !out.status.success() && value["ok"] != true,
            "{args:?} from a foreign shell must be refused: {value}"
        );
    }
    assert_eq!(
        fs::read(leader.ws.join(".team/runtime/state.json")).unwrap(),
        before,
        "refusals write nothing"
    );
    assert!(leader.host_alive(), "the leader keeps running");
}
