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
//! - the host's stdout carries only protocol frames; with `--jsonl-envelope` every line is a
//!   v1 envelope opened by a state snapshot, and frontend requests are pinned to the bound
//!   thread (only thread/read, thread/queue/list and thread/queue/add reach Codex);
//! - the Team MCP reaches the native server without writing `$CODEX_HOME`, over stdio only.
//!
//! Spelling and fields follow CORE_API_CONTRACT.md (core 493e0fd8): `send leader --detail
//! --json` reports `route: codex_app_server` and `disposition: queued`; the host is the
//! detached process named by `leader_receiver.host_pid`/`host_birth`, which outlives its
//! frontend and is closed here by SIGTERM to that pid.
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
use std::sync::{Arc, Mutex};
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
    /// A stalled GUI reads the opening snapshot, then keeps its read end open and never reads
    /// again; dropping this sender closes that read end (the GUI departs).
    stalled: Option<std::sync::mpsc::Sender<()>>,
    /// Launched with `--jsonl-envelope`: its opening snapshot is the readiness signal.
    envelope: bool,
    /// What a reading GUI has received, line by line.
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for Leader {
    fn drop(&mut self) {
        self.host.take();
        // The host detaches from the frontend's group: close it by its published pid, then
        // sweep only processes whose argv names this case root (the scripted codex, its MCP).
        if let Some(pid) = self.host_pid() {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .status();
            let end = Instant::now() + Duration::from_secs(10);
            while self.pid_alive(pid) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let marker = self.root.to_string_lossy().into_owned();
        if let Ok(out) = Command::new("/bin/ps")
            .args(["-ww", "-axo", "pid=,command="])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let (pid, command) = line.trim_start().split_once(' ').unwrap_or_default();
                if command.contains(&marker) && pid != std::process::id().to_string() {
                    let _ = Command::new("/bin/kill").args(["-KILL", pid]).status();
                }
            }
        }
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
            envelope: false,
            lines: Arc::default(),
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

    /// The GUI: a parent holding the frontend's stdio. `gui_reads=false` models a stalled GUI.
    /// Raw mode has no public ready signal, so cases that deliver use `--jsonl-envelope` and
    /// wait for its opening snapshot (the frontend is attached; the launch is over).
    fn launch(&mut self, gui_reads: bool, extra: &[&str]) {
        self.envelope = extra.contains(&"--jsonl-envelope");
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_team-agent")));
        command
            .args(["codex", "--mode", "app-server", "--host", "process"])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(fs::File::create(self.root.join("host.stderr")).unwrap());
        let mut host =
            proc_guard::FixtureGroup::spawn(&mut command, &self.root, Duration::from_secs(110));
        let stdout = host.stdout.take().expect("GUI pipe");
        self.host = Some(host);
        let sink = Arc::clone(&self.lines);
        let (depart, stall) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines().map_while(Result::ok);
            for line in lines.by_ref() {
                sink.lock().unwrap().push(line);
                if !gui_reads {
                    let _ = stall.recv(); // stall with the pipe open until the GUI departs
                    return;
                }
            }
        });
        if !gui_reads {
            self.stalled = Some(depart);
        }
    }

    fn received(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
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

    fn state(&self) -> Value {
        fs::read(self.ws.join(".team/runtime/state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    }

    fn receiver(&self) -> Value {
        let state = self.state();
        state["teams"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, t)| t["leader_receiver"].clone())
            .find(|r| r["status"] == "attached")
            .unwrap_or(Value::Null)
    }

    fn host_pid(&self) -> Option<u32> {
        self.receiver()["host_pid"].as_u64().map(|p| p as u32)
    }

    fn pid_alive(&self, pid: u32) -> bool {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// The frontend this test launched (the GUI's direct child).
    fn frontend_alive(&mut self) -> bool {
        self.host
            .as_mut()
            .is_some_and(|h| h.try_wait().unwrap().is_none())
    }

    /// The published process host, which is not the frontend.
    fn host_alive(&self) -> bool {
        let receiver = self.receiver();
        receiver["host"] == "process"
            && receiver["pane_id"].is_null()
            && self.host_pid().is_some_and(|pid| self.pid_alive(pid))
    }

    /// `team-agent locate` lists the leader as a live process-hosted endpoint.
    fn located(&self) -> bool {
        let out = self
            .command(Path::new(env!("CARGO_BIN_EXE_team-agent")))
            .args(["locate", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout).is_ok_and(|v| {
            v["endpoints"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|e| e["agent"] == "leader" && e["host"] == "process")
        })
    }

    /// Ready = the native thread exists, the Team MCP handshake happened in its subtree, the
    /// team publishes an attached leader receiver, and `locate` reports that leader live.
    fn wait_ready(&mut self) {
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end {
            if !self.frontend_alive() {
                panic!(
                    "the frontend exited before readiness\n{}",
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
            let streaming = !self.envelope || !self.received().is_empty();
            if thread.is_some() && handshake && attached && streaming && self.located() {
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
            .args(["send", "leader", "--detail", "--json"])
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

fn delivered(receipt: &Value) {
    assert_eq!(receipt["stored"], true, "stored first: {receipt}");
    assert_eq!(
        receipt["live"], true,
        "submitted to the bound thread: {receipt}"
    );
    assert_eq!(receipt["route"], "codex_app_server", "{receipt}");
    assert_eq!(
        receipt["disposition"], "queued",
        "queued, not consumed: {receipt}"
    );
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
    leader.launch(true, &["--jsonl-envelope"]);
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
    delivered(&idle);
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
    delivered(&busy);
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
    assert!(
        !leader.root.join("codex-home/config.toml").exists(),
        "the Team MCP is handed over per launch; the user's CODEX_HOME is never written"
    );
    assert!(
        !leader
            .log()
            .iter()
            .any(|e| e.get("unsupported_listen").is_some()),
        "the host speaks to its own native server over stdio\n{}",
        leader.diagnostics()
    );
}

#[test]
fn a_stalled_then_departed_gui_blocks_neither_delivery_nor_the_host() {
    let mut leader = Leader::new("slowgui");
    // Each turn floods 8 MiB of deltas toward a GUI that never reads its stdout.
    fs::write(leader.bin.join("flood"), (8 * 1024 * 1024).to_string()).unwrap();
    leader.launch(false, &["--jsonl-envelope"]);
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
    use std::io::Write;
    let mut leader = Leader::new("stdout");
    leader.launch(true, &[]);
    leader.wait_ready();
    // Raw mode has no attach signal and the host never replays (the launch is ready before
    // its own frontend attaches). Prove the attach first: a pinned thread/read sent on the
    // GUI's stdin is only answered through an attached frontend. Keep stdin open throughout.
    let tid = leader
        .log()
        .iter()
        .find_map(|e| e["thread"].as_str().map(str::to_owned))
        .expect("the native thread id");
    let mut gui = leader.host.as_mut().unwrap().stdin.take().unwrap();
    writeln!(
        gui,
        "{}",
        json!({"id": "m39-attach", "method": "thread/read", "params": {"threadId": tid}})
    )
    .unwrap();
    gui.flush().unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    let attached = |lines: &[String]| {
        lines.iter().any(|l| {
            serde_json::from_str::<Value>(l)
                .is_ok_and(|f| f["id"] == "m39-attach" && f.get("result").is_some())
        })
    };
    while !attached(&leader.received()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        attached(&leader.received()),
        "the raw frontend answers a pinned request: {:?}\n{}",
        leader.received(),
        leader.diagnostics()
    );
    // Raw mode has no ready signal: a send racing the launch may be stored only, so retry
    // with fresh ids until one is queued (this case checks framing, not exactly-once).
    let mut receipt = Value::Null;
    for i in 0..10 {
        receipt = leader
            .send(&[
                "--message-id",
                &format!("m39-stdout-{i}"),
                "M39_STDOUT_MARK",
            ])
            .1;
        if receipt["live"] == true {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    delivered(&receipt);
    leader.wait_queue_adds(1, Duration::from_secs(10));
    let end = Instant::now() + Duration::from_secs(10);
    while !leader
        .received()
        .iter()
        .any(|l| l.contains("turn/completed"))
        && Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    let lines = leader.received();
    assert!(
        lines.iter().any(|l| l.contains("turn/completed")),
        "the GUI sees the native turn: {lines:?}\n{}",
        leader.diagnostics()
    );
    for line in &lines {
        let frame: Value = serde_json::from_str(line).unwrap_or_else(|_| {
            panic!("non-JSON on the GUI channel: {line:?} (receipt {receipt})")
        });
        assert!(
            frame.get("method").is_some() || frame.get("id").is_some(),
            "only protocol frames, never summaries or acknowledgements: {line}"
        );
        assert!(
            frame.get("kind").is_none() && frame.get("payload").is_none(),
            "without opt-in the frames are raw native JSONL: {line}"
        );
    }
    drop(gui);
}

#[test]
fn an_enveloped_frontend_sees_a_snapshot_and_is_pinned_to_the_bound_thread() {
    use std::io::Write;
    let mut leader = Leader::new("envelope");
    leader.launch(true, &["--jsonl-envelope"]);
    leader.wait_ready();
    let parsed = |lines: &[String]| -> Vec<Value> {
        lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("non-JSON: {l:?}")))
            .collect()
    };
    let end = Instant::now() + Duration::from_secs(10);
    while leader.received().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let first = parsed(&leader.received())
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no state snapshot\n{}", leader.diagnostics()));
    assert!(
        first["v"] == 1
            && first["provider"] == "codex"
            && first["seq"] == 1
            && first["kind"] == "activity",
        "a current binding starts with a state snapshot: {first}"
    );
    let tid = first["payload"]["sessionId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        !tid.is_empty(),
        "the snapshot names the bound thread: {first}"
    );
    let (_, receipt) = leader.send(&["--message-id", "m39-env", "M39_ENVELOPE_MARK"]);
    delivered(&receipt);
    let adds = leader.wait_queue_adds(1, Duration::from_secs(10));
    assert_eq!(adds.len(), 1, "{receipt}");
    assert_eq!(
        adds[0]["params"]["threadId"],
        tid.as_str(),
        "the snapshot thread is the bound thread"
    );

    let input = |text: &str| json!([{"type": "text", "text": text, "text_elements": []}]);
    let mut gui = leader.host.as_mut().unwrap().stdin.take().unwrap();
    for frame in [
        json!({"id": "m39-read", "method": "thread/read", "params": {"threadId": tid}}),
        json!({"id": "m39-gui-q", "method": "thread/queue/add", "params": {"threadId": tid,
            "clientUserMessageId": "m39-gui-q", "input": input("M39_GUI_QUEUE")}}),
    ] {
        writeln!(gui, "{frame}").unwrap();
    }
    gui.flush().unwrap();
    let adds = leader.wait_queue_adds(2, Duration::from_secs(10));
    assert!(
        adds.iter()
            .any(|a| text(a).contains("M39_GUI_QUEUE") && a["params"]["threadId"] == tid.as_str()),
        "the frontend may queue on the pinned thread: {adds:?}\nGUI received: {:?}\n{}",
        leader.received(),
        leader.diagnostics()
    );
    let end = Instant::now() + Duration::from_secs(10);
    let response = loop {
        let found = parsed(&leader.received())
            .into_iter()
            .find(|e| e["payload"]["id"] == "m39-read" && e["payload"].get("result").is_some());
        if found.is_some() || Instant::now() > end {
            break found;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        response.is_some_and(|r| r["kind"] == "response"),
        "a pinned thread/read is answered with its native id: {:?}\n{}",
        leader.received(),
        leader.diagnostics()
    );
    // Refused requests may end this frontend connection; they must never reach Codex.
    for frame in [
        json!({"id": "m39-start", "method": "turn/start", "params": {"threadId": tid, "input": input("M39_GUI_START")}}),
        json!({"id": "m39-steer", "method": "turn/steer", "params": {"threadId": tid, "input": input("M39_GUI_STEER")}}),
        json!({"id": "m39-other", "method": "thread/read", "params": {"threadId": "m39-not-bound"}}),
    ] {
        let _ = writeln!(gui, "{frame}");
    }
    let _ = gui.flush();
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        leader.forbidden_frames().is_empty(),
        "turn/start and turn/steer from the frontend never reach Codex: {:?}",
        leader.forbidden_frames()
    );
    assert!(
        !leader
            .frames("thread/read")
            .iter()
            .any(|f| f["params"]["threadId"] == "m39-not-bound"),
        "a request naming another thread never reaches Codex"
    );
    let all = parsed(&leader.received());
    for (i, e) in all.iter().enumerate() {
        assert!(
            e["v"] == 1
                && e["provider"] == "codex"
                && e["generation"] == first["generation"]
                && e["seq"] == (i + 1) as u64
                && e.get("payload").is_some()
                && [
                    "activity",
                    "delta",
                    "tool",
                    "request",
                    "response",
                    "turn_complete",
                    "error"
                ]
                .contains(&e["kind"].as_str().unwrap_or_default()),
            "every stdout line is a v1 envelope in order: {e}"
        );
    }
    assert!(
        first["generation"].as_str().is_some_and(|g| !g.is_empty()),
        "{first}"
    );
    assert!(leader.host_alive(), "the host keeps running");
}

#[test]
fn a_refused_queue_is_reported_and_never_rerouted() {
    let mut leader = Leader::new("noqueue");
    leader.launch(true, &["--jsonl-envelope"]);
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
    assert_ne!(
        receipt["disposition"], "queued",
        "a refused submission is not queued: {receipt}"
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
    leader.launch(true, &["--jsonl-envelope"]); // the GUI reads but never answers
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
    leader.launch(true, &[]);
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
