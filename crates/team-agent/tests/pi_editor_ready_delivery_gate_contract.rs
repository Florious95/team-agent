//! Issue #529: deterministic witnesses for the delivery side of Pi editor readiness in the delivery contract (a
//! message is typed only into the recipient's own verified live pane, as one paste and one submit), and for its
//! boundary rule: Pi editor readiness waits only for startup, never for the member to be idle.
//!
//! A Pi seat whose runtime entry publishes `pi_editor_generation` accepts a framed message only after its
//! `editor-submit-ready` file holds that same generation (a value left by an earlier incarnation does not count);
//! if the file is still wrong at the input deadline the send gets `target_not_ready` and nothing is typed.
//! A seat with no generation must be restarted. A ready, busy seat is typed at once: the wait is for
//! startup, never for idleness. These tests drive the public CLI against a private
//! tmux server whose panes run a scripted Pi composer that records every paste and key in `<root>/<seat>.events`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(unix)]

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[path = "support/direct_fixture.rs"]
mod direct_fixture;

const TEAM: &str = "alpha";
/// The session the Pi worker's launch command names.
const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const GENERATION: &str = "hf1b-team-generation-1";
/// The seat's current incarnation, as its runtime entry publishes it.
const EDITOR_NOW: &str = "hf1b-editor-generation-2";
/// What an earlier incarnation of the same seat left in `editor-submit-ready`.
const EDITOR_BEFORE: &str = "hf1b-editor-generation-1";
/// Rescue contract (#572): the follow-up checks about 90 s after the submit and concludes within 120 s (plus CLI
/// slack).
const CONCLUSION_BUDGET: Duration = Duration::from_secs(140);
/// "Typed at once": far below the 60 s input deadline, generous for a loaded CI host.
const AT_ONCE: Duration = Duration::from_secs(15);
const MESSAGE: &str = "hf1b editor gate witness: reply with the word ready";

/// Scripted composer. argv: root seat dialect(pi|claude|raw) swallow [prefill].
/// Control file `<root>/<seat>.ctl` (one word, re-read when its content changes):
/// `busy`, `normal`, `clear` (the user empties the box), `garble` (no editor drawn).
const FAKE_COMPOSER: &str = r#"
import hashlib, json, os, select, signal, sys, time, tty
from pathlib import Path
signal.alarm(420)  # bounded lifetime even if the owning test never drops
root, seat, dialect, swallow = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
prefill = sys.argv[5] if len(sys.argv) > 5 else ""
tty.setraw(0)
os.write(1, b"\x1b[?2004h")
events = open(os.path.join(root, seat + ".events"), "a", buffering=1)
def ev(kind, **kw):
    events.write(json.dumps(dict(t=time.time(), ev=kind, **kw)) + "\n")
st = dict(input=prefill, history=[], mode="normal", enters=0, edited=0)
editor = Path(root) / ".team/runtime/pi/alpha" / seat
last_probe = None
RULE = "─" * 100
def render():
    if dialect == "raw":
        return
    if st["mode"] == "garble":
        lines = [" fake agent screen without any editor", " " + st["input"].replace("\n", " "), " ..."]
    elif dialect == "pi":
        lines = [" pi fake 1.8.0"] + ["  " + h for h in st["history"]] + [""]
        if st["mode"] == "busy":
            lines.append("⠋ Working... (esc to interrupt)")
        lines.append(RULE)
        lines += [" " + l for l in (st["input"].split("\n") if st["input"] else [""])]
        lines += [RULE, " ~/fake  0.0%/200k  fake-model"]
    else:
        lines = [" ✻ Fake Claude Code"] + ["❯ " + h for h in st["history"]] + [""]
        if st["mode"] == "busy":
            lines.append("✻ Sprouting… (3s · esc to interrupt)")
        lines.append(RULE)
        rows = st["input"].split("\n") if st["input"] else [""]
        lines += ["❯ " + rows[0]] + ["  " + l for l in rows[1:]]
        lines += [RULE, "  ? for shortcuts"]
    os.write(1, ("\x1b[2J\x1b[H" + "\r\n".join(lines)).encode())
def enter():
    st["enters"] += 1
    if st["mode"] == "busy":
        ev("enter", action="while_busy", input=st["input"])
    elif st["enters"] <= swallow:
        ev("enter", action="swallowed", input=st["input"])
    elif st["input"]:
        ev("enter", action="submitted", input=st["input"])
        st["history"] += st["input"].split("\n")
        st["input"] = ""
    else:
        ev("enter", action="empty")
    render()
ctl = os.path.join(root, seat + ".ctl")
last_ctl = None
render()
open(os.path.join(root, seat + ".ready"), "w").close()
ev("ready", pid=os.getpid(), input=st["input"])
buf, in_paste, paste = b"", False, b""
while True:
    if select.select([0], [], [], 0.1)[0]:
        chunk = os.read(0, 65536)
        if not chunk:
            break
        buf += chunk
    while buf:
        if in_paste:
            end = buf.find(b"\x1b[201~")
            if end < 0:
                paste, buf = paste + buf, b""
                break
            paste += buf[:end]
            buf = buf[end + 6:]
            text = paste.decode("utf-8", "replace").replace("\r", "\n")
            st["input"] += text
            st["edited"] = time.time_ns() // 1_000_000
            ev("paste", text=text)
            in_paste, paste = False, b""
            render()
            continue
        if buf.startswith(b"\x1b[200~"):
            in_paste, buf = True, buf[6:]
            continue
        if buf.startswith(b"\x1b") and len(buf) < 6 and b"\x1b[200~".startswith(buf):
            break  # an incomplete paste opener; wait for the rest
        byte, buf = buf[:1], buf[1:]
        if byte == b"\r":
            enter()
        elif byte == b"\x1b":
            ev("escape")
        elif byte == b"\x03":
            ev("ctrl_c")
        else:
            st["input"] += byte.decode("utf-8", "replace")
            st["edited"] = time.time_ns() // 1_000_000
            ev("typed", byte=byte.decode("utf-8", "replace"))
            render()
    try:
        word = open(ctl).read().strip()
    except OSError:
        word = None
    if word and word != last_ctl:
        last_ctl = word
        if word == "clear":
            st["edited"] = time.time_ns() // 1_000_000
            st["input"] = ""
            ev("cleared")
        else:
            st["mode"] = word
            ev("mode", mode=word)
        render()
    # Only report the actual editor. No session acceptance or screen reconstruction.
    if dialect != "pi":
        continue
    for probe in editor.glob("editor-probe-*"):
        if probe.name == last_probe:
            continue
        last_probe = probe.name
        text = st["input"]
        result = dict(name=probe.name, generation=(editor / "editor-submit-ready").read_text(),
                      digest=hashlib.sha256(text.strip().encode()).hexdigest(), empty=not text,
                      editedAt=st["edited"], idle=st["mode"] != "busy", selecting=st["mode"] == "menu")
        tmp = editor / "observation.tmp"
        tmp.write_text(json.dumps(result))
        tmp.replace(editor / "editor-observation")
        ev("observed")
"#;

#[derive(Clone, Debug)]
struct Seat {
    name: String,
    pane: String,
    pid: u32,
    spawned_at: String,
}

struct Rig {
    root: PathBuf,
    socket: String,
    session: String,
    script: PathBuf,
    started: bool,
}

impl Rig {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("hf1b-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(base.join(".team/runtime")).unwrap();
        let root = std::fs::canonicalize(&base).unwrap();
        let socket = std::env::temp_dir()
            .join(format!("hf1b-{}-{n}.sock", std::process::id()))
            .to_string_lossy()
            .into_owned();
        // The legacy recipient check requires compiler::default_session_name.
        let session = format!("team-{}-{TEAM}", team_agent::tmux_backend::workspace_short_hash_pub(&root));
        let script = root.join("fake_composer.py");
        std::fs::write(&script, FAKE_COMPOSER).unwrap();
        Self { root, socket, session, script, started: false }
    }

    fn tmux(&self, args: &[&str]) -> std::process::Output {
        Command::new("tmux").arg("-S").arg(&self.socket).args(args).output().expect("run tmux")
    }

    fn spawn(&mut self, name: &str, dialect: &str) -> Seat {
        let host = if dialect == "pi" { direct_fixture::pi_host(SESSION) } else { String::new() };
        let command = format!("exec {host}python3 '{}' '{}' '{name}' {dialect} 0", self.script.display(), self.root.display());
        let spawned_at = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
        let target = format!("{}:", self.session);
        let cwd = self.root.display().to_string();
        let output = if self.started {
            self.tmux(&["new-window", "-d", "-t", &target, "-n", name, "-c", &cwd, "-P", "-F", "#{pane_id} #{pane_pid}", &command])
        } else {
            self.started = true;
            self.tmux(&["new-session", "-d", "-s", &self.session, "-n", name, "-c", &cwd, "-x", "120", "-y", "40",
                "-P", "-F", "#{pane_id} #{pane_pid}", &command])
        };
        assert!(output.status.success(), "fixture: tmux spawn failed: {}", String::from_utf8_lossy(&output.stderr));
        // Session owner markers, as a Team Agent launch writes them, so a team stop owns this session.
        let root = self.root.display().to_string();
        for (option, value) in [("@team_agent_owner_workspace", root.as_str()), ("@team_agent_owner_team", TEAM),
            ("@team_agent_owner_generation", GENERATION)] {
            assert!(self.tmux(&["set-option", "-t", &self.session, option, value]).status.success(), "fixture: {option}");
        }
        let ready = self.root.join(format!("{name}.ready"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "fixture: composer {name} never became ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_file(&ready).ok();
        let pane = String::from_utf8(output.stdout).unwrap();
        let pane = pane.split_whitespace().next().unwrap().to_string();
        let out = self.tmux(&["display-message", "-p", "-t", &pane, "#{pane_pid}"]);
        let pid = String::from_utf8_lossy(&out.stdout).trim().parse().expect("fixture: pane pid");
        Seat { name: name.into(), pane, pid, spawned_at }
    }

    /// Legacy-runtime team with one Pi worker (optionally publishing `pi_editor_generation`) and a plain leader pane.
    fn write_state(&self, worker: &Seat, editor_generation: Option<&str>, leader: &Seat) {
        let mut row = json!({
            "provider": "pi", "status": "running", "pane_id": worker.pane, "session_id": SESSION,
            "pane_pid": worker.pid, "window": worker.name, "spawned_at": worker.spawned_at,
        });
        if let Some(generation) = editor_generation { row["pi_editor_generation"] = json!(generation); }
        let state = json!({
            "active_team_key": TEAM, "tmux_socket": self.socket, "session_name": self.session, "generation": GENERATION,
            "teams": {TEAM: {
                "team_id": TEAM, "team_key": TEAM, "generation": GENERATION, "status": "running", "tmux_socket": self.socket,
                "session_name": self.session, "agents": {worker.name.clone(): row},
                "leader_receiver": {"mode": "direct_tmux", "status": "attached", "pane_id": leader.pane,
                    "pane_pid": leader.pid, "window_name": leader.name, "spawned_at": leader.spawned_at},
            }},
        });
        std::fs::write(self.root.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }

    /// What the seat's extension writes once the real submit handler is installed.
    fn editor_ready(&self, seat: &str, generation: &str) {
        let dir = self.root.join(".team/runtime/pi").join(TEAM).join(seat);
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("editor-submit-ready.tmp");
        std::fs::write(&tmp, generation).unwrap();
        std::fs::rename(&tmp, dir.join("editor-submit-ready")).unwrap();
    }

    /// The operator's CLI, isolated from the caller: a cleared environment (no TMUX,
    /// TMUX_PANE or TEAM_AGENT_* identity), a private HOME and the workspace as cwd.
    fn command(&self, args: &[&str]) -> Command {
        let home = self.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear().env("PATH", std::env::var("PATH").unwrap_or_default()).env("HOME", &home)
            .env("TMPDIR", std::env::temp_dir()).env("LANG", "en_US.UTF-8").current_dir(&self.root);
        for key in ["USER", "TEAM_AGENT_TEST_TMP"] {
            if let Some(value) = std::env::var_os(key) { command.env(key, value); }
        }
        command.args(args).args(["--workspace", self.root.to_str().unwrap(), "--team", TEAM, "--json"]);
        command
    }

    fn cli(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().expect("run team-agent")
    }

    fn send(&self, seat: &str) -> (Value, Duration) {
        let started = Instant::now();
        let output = self.cli(&["send", "--detail", seat, MESSAGE]);
        (parse_receipt(&output), started.elapsed())
    }

    /// The rescue value the inbox read shows for `message_id`, polled until it leaves `scheduled`.
    fn conclusion(&self, seat: &str, message_id: &str, from: Instant) -> Option<String> {
        let mut last = None;
        while from.elapsed() < CONCLUSION_BUDGET {
            let output = self.cli(&["inbox", seat, "-n", "200"]);
            let inbox: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
            last = inbox["messages"].as_array().into_iter().flatten()
                .find(|m| m["message_id"] == message_id).and_then(|m| m["rescue"].as_str().map(str::to_owned));
            if last.as_deref().is_some_and(|value| value != "scheduled") { return last; }
            std::thread::sleep(Duration::from_secs(2));
        }
        last
    }

    fn events(&self, seat: &str) -> Vec<Value> {
        std::fs::read_to_string(self.root.join(format!("{seat}.events"))).unwrap_or_default()
            .lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    fn count(&self, seat: &str, kind: &str) -> usize {
        self.events(seat).iter().filter(|e| e["ev"] == kind).count()
    }

    /// Keys that reached the composer: pastes, Enters, typed bytes, Escape and Ctrl-C.
    fn keys(&self, seat: &str) -> Vec<Value> {
        self.events(seat).into_iter().filter(|e| ["paste", "enter", "typed", "escape", "ctrl_c"].contains(&e["ev"].as_str().unwrap_or(""))).collect()
    }

    fn control(&self, seat: &str, word: &str) {
        std::fs::write(self.root.join(format!("{seat}.ctl")), word).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.events(seat).iter().any(|e| e["ev"] == "mode" && e["mode"] == word) {
            assert!(Instant::now() < deadline, "fixture: composer {seat} ignored control {word}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reclaim any open follow-up so no rescue process outlives the case.
    fn stop(&self) {
        let stopped = self.cli(&["stop"]);
        assert!(stopped.status.success(), "fixture: team stop: {} {}",
            String::from_utf8_lossy(&stopped.stdout), String::from_utf8_lossy(&stopped.stderr));
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        if std::thread::panicking() {
            eprintln!("hf1b editor gate rig kept for inspection: {}", self.root.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn parse_receipt(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| json!({
        "unparsed_stdout": String::from_utf8_lossy(&output.stdout),
        "stderr": String::from_utf8_lossy(&output.stderr),
    }))
}

fn assert_physical(receipt: &Value, why: &str) {
    assert!(receipt["status"] == "sent" && receipt["delivery"] == "physical" && receipt["delivery_error"].is_null(),
        "delivery contract (Pi editor readiness): {why}; the send must be a physical success: {receipt}");
}

/// One paste carrying the message and one Enter that submitted it, nothing else.
fn assert_one_paste_one_enter(rig: &Rig, seat: &str, enter_action: &str) {
    let keys = rig.keys(seat);
    let pastes: Vec<&Value> = keys.iter().filter(|e| e["ev"] == "paste").collect();
    let enters: Vec<&Value> = keys.iter().filter(|e| e["ev"] == "enter").collect();
    assert!(pastes.len() == 1 && pastes[0]["text"].as_str().is_some_and(|t| t.contains(MESSAGE)),
        "delivery contract (input): exactly one bracketed paste carries the message; keys={keys:?}");
    assert!(enters.len() == 1 && enters[0]["action"] == enter_action,
        "delivery contract (boundary rules): exactly one Enter ({enter_action}), no third Enter, no replay; keys={keys:?}");
    assert_eq!(keys.len(), 2, "no other key reaches the composer (no Escape, Ctrl-C or typed bytes): {keys:?}");
}

fn wait_for_keys(rig: &Rig, seat: &str, wanted: usize, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if rig.keys(seat).len() >= wanted { return true; }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn ready_but_busy_pi_seat_is_typed_at_once_without_waiting_for_idle() {
    let mut rig = Rig::new("busy");
    let worker = rig.spawn("worker", "pi");
    let leader = rig.spawn("leader", "raw");
    rig.write_state(&worker, Some(EDITOR_NOW), &leader);
    rig.editor_ready("worker", EDITOR_NOW);
    rig.control("worker", "busy");
    let (receipt, elapsed) = rig.send("worker");
    assert_physical(&receipt, "a ready Pi seat that is busy is typed as usual");
    assert!(elapsed < AT_ONCE,
        "delivery contract (boundary rules): Pi editor readiness waits only for startup, never for the member to be \
         idle; the send to a ready, busy seat took {elapsed:?}");
    assert!(wait_for_keys(&rig, "worker", 2, Duration::from_secs(5)), "fixture: keys never arrived: {:?}", rig.events("worker"));
    assert_one_paste_one_enter(&rig, "worker", "while_busy");
    rig.stop();
}

#[test]
fn seat_without_editor_generation_requires_restart_and_gets_zero_keys() {
    let mut rig = Rig::new("nogen");
    let worker = rig.spawn("worker", "pi");
    let leader = rig.spawn("leader", "raw");
    rig.write_state(&worker, None, &leader);
    rig.editor_ready("worker", EDITOR_BEFORE);
    let (receipt, elapsed) = rig.send("worker");
    rig.stop();
    let keys = rig.keys("worker");
    assert!(keys.is_empty() && receipt["stored"] == true && receipt["live"] == false
        && receipt["delivery_error"].as_str().is_some_and(|e| e.contains("target_not_ready"))
        && receipt.to_string().to_ascii_lowercase().contains("restart")
        && receipt.get("rescue").is_none(),
        "missing generation: store only, require restart and refuse before any input: {receipt}; keys={keys:?}");
    assert!(elapsed < Duration::from_secs(90), "unbounded wait: {elapsed:?}");
}

#[test]
fn earlier_incarnation_readiness_does_not_count_then_one_paste_one_enter_and_rescue_not_needed() {
    let mut rig = Rig::new("stale");
    let worker = rig.spawn("worker", "pi");
    let leader = rig.spawn("leader", "raw");
    rig.write_state(&worker, Some(EDITOR_NOW), &leader);
    rig.editor_ready("worker", EDITOR_BEFORE);
    let child = rig.command(&["send", "--detail", "worker", MESSAGE]).stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped()).spawn().expect("run team-agent send");
    let sent = Instant::now();
    std::thread::sleep(Duration::from_secs(4));
    let early = rig.keys("worker");
    assert!(early.is_empty(),
        "delivery contract (Pi editor readiness): the seat publishes {EDITOR_NOW} and its readiness file still holds the \
         previous incarnation's {EDITOR_BEFORE} (a value left by an earlier incarnation does not count), so nothing \
         may be typed yet; keys={early:?}");
    // The new incarnation's editor can now submit.
    rig.editor_ready("worker", EDITOR_NOW);
    let output = child.wait_with_output().expect("send finishes");
    let receipt = parse_receipt(&output);
    assert_physical(&receipt, "once editor-submit-ready holds the published generation the message is typed");
    assert!(sent.elapsed() < Duration::from_secs(4) + AT_ONCE,
        "the gated send must finish soon after readiness, not at the input deadline; it took {:?}", sent.elapsed());
    assert!(wait_for_keys(&rig, "worker", 2, Duration::from_secs(5)), "fixture: keys never arrived: {:?}", rig.events("worker"));
    assert_one_paste_one_enter(&rig, "worker", "submitted");
    // The delivery submitted it, so the one later follow-up finds nothing to press.
    assert_eq!(receipt["rescue"], "scheduled", "rescue contract (expected output): a legacy Pi worker is eligible: {receipt}");
    let id = receipt["message_id"].as_str().expect("message_id").to_string();
    let conclusion = rig.conclusion("worker", &id, sent);
    assert_eq!(conclusion.as_deref(), Some("not_needed"),
        "rescue contract (states and branches): the input box no longer holds the message, so the follow-up concludes not_needed");
    assert_one_paste_one_enter(&rig, "worker", "submitted");
    rig.stop();
}

#[test]
fn readiness_that_never_arrives_types_nothing_and_answers_target_not_ready() {
    let mut rig = Rig::new("never");
    let worker = rig.spawn("worker", "pi");
    let leader = rig.spawn("leader", "raw");
    rig.write_state(&worker, Some(EDITOR_NOW), &leader);
    let (receipt, elapsed) = rig.send("worker");
    let error = receipt["delivery_error"].as_str().unwrap_or("").to_string();
    assert!(error.contains("target_not_ready"),
        "delivery contract (Pi editor readiness): if the file is still wrong at the input deadline, the send gets \
         target_not_ready; receipt={receipt}");
    assert_eq!(receipt["stored"], true, "delivery contract (expected output): the record stays stored: {receipt}");
    assert!(receipt.get("rescue").is_none(),
        "rescue contract (trigger and input): a refused delivery never schedules a rescue: {receipt}");
    assert!(elapsed < Duration::from_secs(90), "the wait is bounded by the 60 s input deadline; it took {elapsed:?}");
    assert!(rig.keys("worker").is_empty(), "nothing is typed: zero keys reach the composer; events={:?}", rig.events("worker"));
    assert_eq!(rig.count("worker", "paste"), 0);
}
