//! Issue #572: deterministic witnesses for the rescue contract (a typed message
//! left unsubmitted in its recipient's input box gets one later submit and is
//! never retyped) and for the receipt clause of the delivery contract (a message
//! is typed only into the recipient's own verified live pane, as one paste and
//! one submit).
//!
//! Every case drives the public `team-agent send` CLI against a private tmux
//! server whose panes run a scripted composer (`FAKE_COMPOSER`): it draws the
//! legacy Pi or Claude Code editor that the runtime's own screen readers parse,
//! keeps a bracketed paste visible in its input box, can swallow the first
//! Enter (the Pi 1.7/1.8 "startup still in progress" behaviour), and records
//! every paste, key and screen change in `<root>/<seat>.events`. The rescue
//! conclusion is read only through `team-agent inbox <seat> --json` and the
//! send receipt; the leader notice only through the leader inbox.
//!
//! The rescue follow-up runs about 90 s after the submit and concludes within
//! 120 s, so the eligible cases wait up to `CONCLUSION_BUDGET`. On a build with
//! no rescue they fail fast on the receipt clause. The ineligible cases are
//! preservation guards: green before and after the fix.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(unix)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Rescue contract (#572): one check at about 90 s and one conclusion within
/// 120 s, plus CLI/scheduling slack.
const CONCLUSION_BUDGET: Duration = Duration::from_secs(140);
/// The earliest a later submit may land: the follow-up checks at about 90 s.
const EARLIEST_LATER_SUBMIT: Duration = Duration::from_secs(60);
/// The latest a later submit may land: the conclusion is reached within 120 s.
const LATEST_LATER_SUBMIT: Duration = Duration::from_secs(125);
const TEAM: &str = "alpha";
const GENERATION: &str = "hf1-rescue-generation-1";

/// Scripted composer. argv: root seat dialect(pi|claude|raw, optionally `-wrap`) swallow [prefill].
/// A `-wrap` dialect soft-wraps the input box as the real editors do: Pi wraps at 80 columns and shows at most
/// six rows, scrolling the top ones away under a `─── ↑ N more ───` ruler (Pi 1.7/1.8); Claude wraps at 76
/// columns after the `❯ ` prompt and grows the box.
/// Control file `<root>/<seat>.ctl` (one word, re-read when its content changes):
/// `busy`, `normal`, `clear` (the user empties the box), `garble` (no editor drawn).
const FAKE_COMPOSER: &str = r#"
import json, os, select, signal, sys, time, tty
signal.alarm(420)  # bounded lifetime even if the owning test never drops
import textwrap
root, seat, dialect, swallow = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
wrap = dialect.endswith("-wrap")
dialect = dialect[:-5] if wrap else dialect
def rows_of(text, width):
    rows = []
    for line in (text.split("\n") if text else [""]):
        rows += (textwrap.wrap(line, width) or [""]) if wrap else [line]
    return rows
prefill = sys.argv[5] if len(sys.argv) > 5 else ""
tty.setraw(0)
os.write(1, b"\x1b[?2004h")
events = open(os.path.join(root, seat + ".events"), "a", buffering=1)
def ev(kind, **kw):
    events.write(json.dumps(dict(t=time.time(), ev=kind, **kw)) + "\n")
st = dict(input=prefill, history=[], mode="normal", enters=0)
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
        rows = rows_of(st["input"], 80)
        hidden = max(0, len(rows) - 6) if wrap else 0
        lines.append(RULE if not hidden else "─" * 40 + " ↑ %d more " % hidden + "─" * 40)
        lines += [" " + l for l in rows[hidden:]]
        lines += [RULE, " ~/fake  0.0%/200k  fake-model"]
    else:
        lines = [" ✻ Fake Claude Code"] + ["❯ " + h for h in st["history"]] + [""]
        if st["mode"] == "busy":
            lines.append("✻ Sprouting… (3s · esc to interrupt)")
        lines.append(RULE)
        rows = rows_of(st["input"], 76)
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
            ev("typed", byte=byte.decode("utf-8", "replace"))
            render()
    try:
        word = open(ctl).read().strip()
    except OSError:
        word = None
    if word and word != last_ctl:
        last_ctl = word
        if word == "clear":
            st["input"] = ""
            ev("cleared")
        else:
            st["mode"] = word
            ev("mode", mode=word)
        render()
"#;

/// Scripted `tmux` on PATH for the interrupted case: it forwards everything,
/// counts key presses sent to one pane, and on the second one (the later
/// submit) kills the nearest `team-agent` ancestor instead of forwarding it —
/// the executor dies after recording the press intent and before any key lands.
const TMUX_INTERRUPTER: &str = r#"#!/usr/bin/env python3
import fcntl, json, os, subprocess, sys, time
PANE, LOG, PROTECT = os.environ.get("HF1_PANE", ""), os.environ.get("HF1_LOG", ""), int(os.environ.get("HF1_PROTECT", "0"))
REAL = open(os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "real-tmux")).read().strip()
args = sys.argv[1:]
def aimed():
    return any(a == "-t" and i + 1 < len(args) and PANE and args[i + 1].endswith(PANE) for i, a in enumerate(args))
if PANE and "send-keys" in args and "-X" not in args and aimed():
    with open(LOG, "a+") as log:
        fcntl.flock(log, fcntl.LOCK_EX)
        log.seek(0)
        n = len(log.read().splitlines()) + 1
        log.write(json.dumps({"n": n, "t": time.time(), "args": args, "ppid": os.getppid()}) + "\n")
        log.flush()
    if n == 2:
        pid = os.getppid()
        for _ in range(16):
            if pid <= 1 or pid == PROTECT:
                break
            argv = subprocess.run(["ps", "-o", "args=", "-p", str(pid)], capture_output=True, text=True).stdout.split()
            if any(token.rsplit("/", 1)[-1] == "team-agent" for token in argv[:2]):
                with open(LOG + ".killed", "w") as out:
                    out.write(str(pid))
                os.kill(pid, 9)
                break
            parent = subprocess.run(["ps", "-o", "ppid=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
            pid = int(parent) if parent.isdigit() else 0
        sys.exit(1)
os.execv(REAL, [REAL] + args)
"#;

#[derive(Clone, Debug)]
struct Seat {
    name: String,
    pane: String,
    pid: u32,
    /// Legacy carrier record: the launch time the stop path checks the process birth against.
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
        let base = std::env::temp_dir().join(format!("hf1r-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(base.join(".team/runtime")).unwrap();
        let root = std::fs::canonicalize(&base).unwrap();
        let socket = std::env::temp_dir()
            .join(format!("hf1r-{}-{n}.sock", std::process::id()))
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

    fn spawn(&mut self, name: &str, dialect: &str, swallow: u32, prefill: Option<&str>) -> Seat {
        let command = self.composer_command(name, dialect, swallow, prefill);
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
        self.wait_ready(name);
        let pane = String::from_utf8(output.stdout).unwrap();
        let pane = pane.split_whitespace().next().unwrap().to_string();
        Seat { name: name.into(), pid: self.pane_pid(&pane), pane, spawned_at }
    }

    fn composer_command(&self, name: &str, dialect: &str, swallow: u32, prefill: Option<&str>) -> String {
        let mut command = format!("exec python3 '{}' '{}' '{name}' {dialect} {swallow}", self.script.display(), self.root.display());
        if let Some(prefill) = prefill {
            let path = self.root.join(format!("{name}.prefill"));
            std::fs::write(&path, prefill).unwrap();
            command = format!("exec python3 '{}' '{}' '{name}' {dialect} {swallow} \"$(cat '{}')\"",
                self.script.display(), self.root.display(), path.display());
        }
        command
    }

    fn wait_ready(&self, name: &str) {
        let ready = self.root.join(format!("{name}.ready"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "fixture: composer {name} never became ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_file(&ready).ok();
    }

    fn pane_pid(&self, pane: &str) -> u32 {
        let out = self.tmux(&["display-message", "-p", "-t", pane, "#{pane_pid}"]);
        String::from_utf8_lossy(&out.stdout).trim().parse().expect("fixture: pane pid")
    }

    /// Legacy-runtime team: verified legacy seats (session, window and live pane pid match).
    fn write_state(&self, agents: &[(&Seat, &str)], leader: Value) {
        let mut roster = serde_json::Map::new();
        for (seat, provider) in agents {
            roster.insert(seat.name.clone(), json!({
                "provider": provider, "status": "running", "pane_id": seat.pane,
                "pane_pid": seat.pid, "window": seat.name, "spawned_at": seat.spawned_at,
            }));
        }
        let state = json!({
            "active_team_key": TEAM, "tmux_socket": self.socket, "session_name": self.session, "generation": GENERATION,
            "teams": {TEAM: {
                "team_id": TEAM, "team_key": TEAM, "generation": GENERATION, "status": "running", "tmux_socket": self.socket,
                "session_name": self.session, "leader_receiver": leader, "agents": roster,
            }},
        });
        std::fs::write(self.root.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }

    /// A leader receiver record on `seat`, with an optional `provider_attribution`.
    fn leader_record(seat: &Seat, provider: Option<&str>, attribution: Option<Value>) -> Value {
        let mut record = json!({
            "mode": "direct_tmux", "status": "attached", "pane_id": seat.pane, "pane_pid": seat.pid,
            "window_name": seat.name, "spawned_at": seat.spawned_at,
        });
        if let Some(provider) = provider { record["provider"] = json!(provider); }
        if let Some(attribution) = attribution { record["provider_attribution"] = attribution; }
        record
    }

    /// The operator's CLI, isolated from the caller: a cleared environment (no TMUX,
    /// TMUX_PANE or TEAM_AGENT_* identity), a private HOME and the workspace as cwd.
    fn cli(&self, args: &[&str], path_prefix: Option<&Path>, extra_env: &[(&str, String)]) -> (std::process::Output, Duration) {
        let home = self.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let path = path_prefix.map_or(path.clone(), |prefix| format!("{}:{path}", prefix.display()));
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear().env("PATH", path).env("HOME", &home).env("TMPDIR", std::env::temp_dir())
            .env("LANG", "en_US.UTF-8").current_dir(&self.root);
        for key in ["USER", "TEAM_AGENT_TEST_TMP"] {
            if let Some(value) = std::env::var_os(key) { command.env(key, value); }
        }
        command.args(args).args(["--workspace", self.root.to_str().unwrap(), "--team", TEAM, "--json"]);
        for (key, value) in extra_env { command.env(key, value); }
        let started = Instant::now();
        let output = command.output().expect("run team-agent");
        (output, started.elapsed())
    }

    fn send(&self, seat: &str, content: &str, flags: &[&str]) -> (Value, Duration) {
        self.send_with(seat, content, flags, None, &[])
    }

    fn send_with(&self, seat: &str, content: &str, flags: &[&str], path_prefix: Option<&Path>,
        extra_env: &[(&str, String)]) -> (Value, Duration) {
        let mut args = vec!["send", seat, content];
        args.extend_from_slice(flags);
        let (output, elapsed) = self.cli(&args, path_prefix, extra_env);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| json!({
            "unparsed_stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }));
        (receipt, elapsed)
    }

    fn inbox(&self, seat: &str) -> Vec<Value> {
        let (output, _) = self.cli(&["inbox", seat, "-n", "200"], None, &[]);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        value["messages"].as_array().cloned().unwrap_or_default()
    }

    /// The `rescue` value the inbox read shows for `message_id`, wherever the
    /// record carries it (the contract fixes the field name and values, not the nesting).
    fn rescue(&self, seat: &str, message_id: &str) -> Option<String> {
        self.inbox(seat).iter().find(|m| contains_string(m, message_id)).and_then(find_rescue)
    }

    /// Poll the inbox until `message_id` shows a rescue conclusion other than `scheduled`.
    fn conclusion(&self, seat: &str, message_id: &str, from: Instant, budget: Duration) -> Option<String> {
        let mut last = None;
        while from.elapsed() < budget {
            last = self.rescue(seat, message_id);
            if last.as_deref().is_some_and(|value| value != "scheduled") {
                return last;
            }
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

    fn enters(&self, seat: &str) -> Vec<Value> {
        self.events(seat).into_iter().filter(|e| e["ev"] == "enter").collect()
    }

    fn control(&self, seat: &str, word: &str) {
        std::fs::write(self.root.join(format!("{seat}.ctl")), word).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let wanted = if word == "clear" { "cleared" } else { "mode" };
        while !self.events(seat).iter().any(|e| e["ev"] == wanted && (word == "clear" || e["mode"] == word)) {
            assert!(Instant::now() < deadline, "fixture: composer {seat} ignored control {word}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the seat's composer has the delivery paste and its swallowed (or consumed) Enter.
    fn delivered(&self, seat: &str, action: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(self.count(seat, "paste") == 1 && self.enters(seat).iter().any(|e| e["action"] == action)) {
            assert!(Instant::now() < deadline,
                "fixture: {seat} never showed one paste and a {action} Enter; events={:?}", self.events(seat));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn leader_notices(&self) -> Vec<String> {
        self.inbox("leader").iter().map(Value::to_string).filter(|text| text.contains("rescue failed for")).collect()
    }

    fn screen(&self, pane: &str) -> String {
        String::from_utf8_lossy(&self.tmux(&["capture-pane", "-p", "-t", pane]).stdout).into_owned()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        if std::thread::panicking() {
            eprintln!("hf1 rescue rig kept for inspection: {}", self.root.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn contains_string(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => text == needle,
        Value::Array(items) => items.iter().any(|item| contains_string(item, needle)),
        Value::Object(map) => map.values().any(|item| contains_string(item, needle)),
        _ => false,
    }
}

fn find_rescue(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => map.get("rescue").and_then(Value::as_str).map(str::to_string)
            .or_else(|| map.values().find_map(find_rescue)),
        Value::Array(items) => items.iter().find_map(find_rescue),
        _ => None,
    }
}

fn message_id(receipt: &Value) -> String {
    receipt["message_id"].as_str().unwrap_or_else(|| panic!("fixture: receipt has no message_id: {receipt}")).to_string()
}

/// Fixture precondition: the send itself is today's physical success.
fn assert_physical(receipt: &Value) {
    assert!(receipt["status"] == "sent" && receipt["delivery"] == "physical",
        "fixture: the send must be a physical success before any rescue clause applies: {receipt}");
}

/// Rescue contract, expected output: "an eligible send's receipt adds \"rescue\": \"scheduled\"".
fn assert_scheduled(receipt: &Value, who: &str) {
    assert_physical(receipt);
    assert_eq!(receipt["rescue"], "scheduled",
        "rescue contract (expected output): the receipt of an eligible send to {who} must add \"rescue\": \"scheduled\" \
         (accepted stays null); receipt={receipt}");
    assert!(receipt["accepted"].is_null(), "delivery contract: accepted stays null with a rescue: {receipt}");
}

/// Rescue contract, trigger and input / expected output: an ineligible send's receipt carries no `rescue`.
fn assert_not_scheduled(receipt: &Value, why: &str) {
    assert!(receipt.get("rescue").is_none(),
        "rescue contract (trigger and input): {why} is not eligible, so its receipt must not carry rescue; receipt={receipt}");
}

/// Rescue contract, boundary rules: "the send command never waits for it".
fn assert_send_did_not_wait(elapsed: Duration) {
    assert!(elapsed < Duration::from_secs(30),
        "rescue contract (boundary rules): the send command must never wait for the follow-up; it took {elapsed:?}");
}

const STUCK: &str = "hf1 rescue witness: reply with the word ready";

/// Eligible recipient whose first Enter is swallowed: one later Enter, `submitted`.
fn stuck_then_submitted(dialect: &str, as_leader: bool) {
    let mut rig = Rig::new(&format!("sub-{dialect}"));
    let (recipient, seat) = if as_leader {
        let leader = rig.spawn("leader", dialect, 1, None);
        let helper = rig.spawn("helper", "raw", 0, None);
        rig.write_state(&[(&helper, "codex")],
            Rig::leader_record(&leader, Some(dialect), Some(json!("attributed"))));
        ("leader", leader)
    } else {
        let worker = rig.spawn("worker", dialect, 1, None);
        let leader = rig.spawn("leader", "raw", 0, None);
        rig.write_state(&[(&worker, dialect)], Rig::leader_record(&leader, None, None));
        ("worker", worker)
    };
    let (receipt, elapsed) = rig.send(recipient, STUCK, &[]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, &format!("a {dialect} {recipient}"));
    assert_send_did_not_wait(elapsed);
    rig.delivered(&seat.name, "swallowed");
    let id = message_id(&receipt);
    let conclusion = rig.conclusion(recipient, &id, sent_at, CONCLUSION_BUDGET);
    let enters = rig.enters(&seat.name);
    assert_eq!(conclusion.as_deref(), Some("submitted"),
        "rescue contract (states and branches): the paste still unsubmitted in an idle, unchanged {dialect} input box must get \
         exactly one later submit and read rescue: submitted in the inbox; enters={enters:?}; screen=\n{}",
        rig.screen(&seat.pane));
    std::thread::sleep(Duration::from_secs(5));
    let enters = rig.enters(&seat.name);
    assert_eq!(enters.len(), 2,
        "rescue contract (boundary rules): at most one later submit per record (one delivery Enter + one rescue Enter); {enters:?}");
    assert_eq!(enters[1]["action"], "submitted", "the later submit must submit the waiting paste: {enters:?}");
    assert!(enters[1]["input"].as_str().is_some_and(|input| input.contains(STUCK)), "{enters:?}");
    assert_eq!(rig.count(&seat.name, "paste"), 1,
        "rescue contract (boundary rules): the rescue never re-types the text (exactly one paste)");
    assert_eq!(rig.count(&seat.name, "escape") + rig.count(&seat.name, "ctrl_c"), 0,
        "rescue contract (states and branches): no Escape or Ctrl-C is ever sent; events={:?}", rig.events(&seat.name));
    let first = enters[0]["t"].as_f64().unwrap();
    let later = Duration::from_secs_f64(enters[1]["t"].as_f64().unwrap() - first);
    assert!(later >= EARLIEST_LATER_SUBMIT && later <= LATEST_LATER_SUBMIT,
        "rescue contract (states and branches): the follow-up checks about 90 s after the submit and concludes within 120 s; \
         the later submit landed {later:?} after the first");
    assert!(rig.leader_notices().is_empty(),
        "rescue contract (states and branches): submitted does not notify the leader; notices={:?}", rig.leader_notices());
}

#[test]
fn rescue_pi_worker_swallowed_submit_gets_exactly_one_later_enter_and_reads_submitted() {
    stuck_then_submitted("pi", false);
}

#[test]
fn rescue_claude_worker_swallowed_submit_gets_exactly_one_later_enter_and_reads_submitted() {
    stuck_then_submitted("claude", false);
}

#[test]
fn rescue_attributed_leader_swallowed_submit_gets_exactly_one_later_enter_and_reads_submitted() {
    stuck_then_submitted("claude", true);
}

/// A realistic task: one paragraph longer than any editor row.
const LONG_TASK: &str = "hf1 rescue wrap witness: read the release checklist in docs/release.md and follow it \
    strictly. Your background requirement is in src/a.ts and notes/b.md. Work inside the scratch folder in \
    read-only mode (do not edit any files). Run step 1 following the CLI playbook, apply the admission gate and \
    scannable format strictly, and send only your compliant frontstage output back to the leader.";
/// Wraps to two editor rows: with the two framing rows it still fits Pi's six-row box.
const WRAPPED_TASK: &str = "hf1 rescue wrap witness: read the release checklist in docs/release.md and follow it \
    strictly, then send only your compliant frontstage output back to the leader.";

/// Rescue contract (states and branches): "the input box still shows this paste unsubmitted … → submitted";
/// "the input box no longer holds this text … → not_needed".
/// A message the editor soft-wraps across rows is still in the input box: never `not_needed`.
/// `strict`: every row of the paste is visible, so the conclusion is `submitted` with exactly one later Enter.
/// Otherwise (Pi scrolled its top rows away) a reader that cannot positively see the paste may instead conclude
/// `failed(surface_unreadable)` with exactly one leader notice and no key.
fn wrapped_stuck_message(dialect: &str, provider: &str, task: &str, strict: bool) {
    let mut rig = Rig::new(&format!("wrap-{provider}-{}", task.len()));
    let worker = rig.spawn("worker", dialect, 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, provider)], Rig::leader_record(&leader, None, None));
    let (receipt, elapsed) = rig.send("worker", task, &[]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, &format!("a {provider} worker"));
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", "swallowed");
    let id = message_id(&receipt);
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    std::thread::sleep(Duration::from_secs(5));
    let enters = rig.enters("worker");
    let screen = rig.screen(&worker.pane);
    assert_ne!(conclusion.as_deref(), Some("not_needed"),
        "rescue contract (states and branches): not_needed only when the input box no longer holds the text; the {provider} editor \
         still holds the soft-wrapped message unsubmitted; enters={enters:?}; screen=\n{screen}");
    assert_eq!(rig.count("worker", "paste"), 1, "rescue contract (boundary rules): never re-typed");
    assert_eq!(rig.count("worker", "escape") + rig.count("worker", "ctrl_c"), 0, "no Escape or Ctrl-C");
    let notices = rig.leader_notices();
    if strict || conclusion.as_deref() == Some("submitted") {
        assert_eq!(conclusion.as_deref(), Some("submitted"),
            "rescue contract (states and branches): every row of the paste is visible in the idle, unchanged {provider} input box, so it \
             gets exactly one later submit; enters={enters:?}; screen=\n{screen}");
        assert_eq!(enters.len(), 2, "one delivery Enter and exactly one rescue Enter: {enters:?}");
        assert_eq!(enters[1]["action"], "submitted", "the later submit submits the waiting paste: {enters:?}");
        assert!(enters[1]["input"].as_str().is_some_and(|input| input.contains(task)), "{enters:?}");
        assert!(notices.is_empty(), "submitted does not notify the leader: {notices:?}");
    } else {
        assert_eq!(conclusion.as_deref(), Some("failed(surface_unreadable)"),
            "rescue contract (states and branches): a paste the reader cannot positively see is submitted or failed(surface_unreadable), \
             never left scheduled or not_needed; enters={enters:?}; screen=\n{screen}");
        assert_eq!(enters.len(), 1, "failed sends no key: {enters:?}");
        let text = format!("rescue failed for worker message {id}: surface_unreadable");
        assert!(notices.len() == 1 && notices[0].contains(&text),
            "rescue contract (expected output): exactly one leader notice `{text}`; got {notices:?}");
    }
}

#[test]
fn rescue_pi_message_wrapped_across_editor_rows_still_gets_its_one_later_enter() {
    wrapped_stuck_message("pi-wrap", "pi", WRAPPED_TASK, true);
}

#[test]
fn rescue_pi_long_message_scrolled_under_the_more_ruler_is_never_read_as_not_needed() {
    wrapped_stuck_message("pi-wrap", "pi", LONG_TASK, false);
}

#[test]
fn rescue_claude_message_wrapped_across_composer_rows_still_gets_its_one_later_enter() {
    wrapped_stuck_message("claude-wrap", "claude", LONG_TASK, true);
}

/// Eligible pi worker; `prepare` changes the world after the swallowed Enter.
/// Expect `expected` with zero rescue keys, and one leader notice iff it is a failure.
fn stuck_then(tag: &str, dialect: &str, swallow: u32, expected: &str, prepare: impl FnOnce(&mut Rig, &Seat)) {
    let mut rig = Rig::new(tag);
    let worker = rig.spawn("worker", dialect, swallow, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, dialect)], Rig::leader_record(&leader, None, None));
    let (receipt, elapsed) = rig.send("worker", STUCK, &[]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, &format!("a {dialect} worker"));
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", if swallow > 0 { "swallowed" } else { "submitted" });
    prepare(&mut rig, &worker);
    let id = message_id(&receipt);
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    assert_eq!(conclusion.as_deref(), Some(expected),
        "rescue contract (states and branches): case {tag} must conclude {expected} within 120 s; events={:?}", rig.events("worker"));
    std::thread::sleep(Duration::from_secs(5));
    let enters = rig.enters("worker");
    assert_eq!(enters.len(), 1,
        "rescue contract (states and branches): {expected} sends no key at all; enters={enters:?}");
    assert_eq!(rig.count("worker", "paste"), 1, "rescue contract (boundary rules): never re-typed");
    assert_eq!(rig.count("worker", "escape") + rig.count("worker", "ctrl_c"), 0, "no Escape or Ctrl-C");
    let notices = rig.leader_notices();
    if let Some(reason) = expected.strip_prefix("failed(").and_then(|rest| rest.strip_suffix(')')) {
        let text = format!("rescue failed for worker message {id}: {reason}");
        assert_eq!(notices.len(), 1,
            "rescue contract (states and branches / expected output): failed({reason}) sends exactly one leader notice; notices={notices:?}");
        assert!(notices[0].contains(&text), "rescue contract (expected output): the notice text is `{text}`; got {notices:?}");
    } else {
        assert!(notices.is_empty(), "rescue contract: {expected} does not notify the leader; notices={notices:?}");
    }
}

#[test]
fn rescue_consumed_submission_with_text_only_in_the_transcript_reads_not_needed_and_sends_no_key() {
    // The first Enter submits; the text now sits only in the transcript region above the editor.
    stuck_then("consumed", "pi", 0, "not_needed", |rig, worker| {
        let screen = rig.screen(&worker.pane);
        assert!(screen.contains("hf1 rescue witness"), "fixture: transcript shows the submitted text:\n{screen}");
    });
}

#[test]
fn rescue_cleared_input_box_reads_not_needed_and_sends_no_key() {
    stuck_then("cleared", "pi", 1, "not_needed", |rig, _| rig.control("worker", "clear"));
}

#[test]
fn rescue_busy_pi_recipient_reads_failed_busy_and_sends_no_key() {
    stuck_then("busy-pi", "pi", 1, "failed(busy)", |rig, _| rig.control("worker", "busy"));
}

#[test]
fn rescue_busy_claude_recipient_reads_failed_busy_and_sends_no_key() {
    stuck_then("busy-claude", "claude", 1, "failed(busy)", |rig, _| rig.control("worker", "busy"));
}

#[test]
fn rescue_unreadable_surface_reads_failed_surface_unreadable_and_sends_no_key() {
    stuck_then("garble", "pi", 1, "failed(surface_unreadable)", |rig, _| rig.control("worker", "garble"));
}

#[test]
fn rescue_gone_pane_reads_failed_pane_gone() {
    stuck_then("gone", "pi", 1, "failed(pane_gone)", |rig, worker| {
        assert!(rig.tmux(&["kill-pane", "-t", &worker.pane]).status.success(), "fixture: kill-pane");
    });
}

#[test]
fn rescue_changed_carrier_reads_failed_carrier_changed_and_never_keys_the_new_process() {
    let mut rig = Rig::new("carrier");
    let worker = rig.spawn("worker", "pi", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let (receipt, elapsed) = rig.send("worker", STUCK, &[]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, "a pi worker");
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", "swallowed");
    // Same pane, new carrier process whose input box still shows the same text.
    let text = rig.enters("worker")[0]["input"].as_str().unwrap().to_string();
    let command = rig.composer_command("respawned", "pi", 0, Some(&text));
    let cwd = rig.root.display().to_string();
    assert!(rig.tmux(&["respawn-pane", "-k", "-c", &cwd, "-t", &worker.pane, &command]).status.success(), "fixture: respawn-pane");
    rig.wait_ready("respawned");
    assert_ne!(rig.pane_pid(&worker.pane), worker.pid, "fixture: the carrier pid changed");
    let id = message_id(&receipt);
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    assert_eq!(conclusion.as_deref(), Some("failed(carrier_changed)"),
        "rescue contract (states and branches): a changed carrier process (pid + birth) concludes failed(carrier_changed)");
    std::thread::sleep(Duration::from_secs(5));
    assert!(rig.enters("respawned").is_empty() && rig.count("respawned", "paste") == 0,
        "rescue contract (states and branches): failed(carrier_changed) sends no key to the new process; events={:?}",
        rig.events("respawned"));
    let notices = rig.leader_notices();
    assert_eq!(notices.len(), 1, "rescue contract: one leader notice for a failure; {notices:?}");
    assert!(notices[0].contains(&format!("rescue failed for worker message {id}: carrier_changed")), "{notices:?}");
}

#[test]
fn rescue_duplicate_send_with_the_same_message_id_registers_no_second_rescue() {
    let mut rig = Rig::new("dup");
    let worker = rig.spawn("worker", "pi", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let key = format!("hf1-dup-{}", std::process::id());
    let (first, _) = rig.send("worker", STUCK, &["--message-id", &key]);
    let sent_at = Instant::now();
    assert_scheduled(&first, "a pi worker");
    rig.delivered("worker", "swallowed");
    let (second, elapsed) = rig.send("worker", STUCK, &["--message-id", &key]);
    assert_send_did_not_wait(elapsed);
    assert_ne!(second["rescue"], "scheduled",
        "rescue contract (states and branches): a duplicate send of the same message_id registers no second rescue; {second}");
    let id = message_id(&first);
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    assert_eq!(conclusion.as_deref(), Some("submitted"), "the single rescue still concludes submitted");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(rig.enters("worker").len(), 2,
        "rescue contract (states and branches): at most one rescue per record, even across duplicate sends; {:?}", rig.enters("worker"));
    assert_eq!(rig.count("worker", "paste"), 1, "never re-typed");
}

#[test]
fn rescue_interrupted_after_press_intent_reads_failed_interrupted_and_never_presses_again() {
    let mut rig = Rig::new("interrupt");
    let worker = rig.spawn("worker", "pi", 1, None);
    let other = rig.spawn("other", "pi", 0, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi"), (&other, "pi")], Rig::leader_record(&leader, None, None));
    let wrapper = rig.root.join("wrapper");
    std::fs::create_dir(&wrapper).unwrap();
    let real = Command::new("sh").args(["-c", "command -v tmux"]).output().unwrap();
    std::fs::write(wrapper.join("real-tmux"), String::from_utf8_lossy(&real.stdout).trim()).unwrap();
    std::fs::write(wrapper.join("tmux"), TMUX_INTERRUPTER).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(wrapper.join("tmux"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let log = rig.root.join("keys.log");
    let env = [("HF1_PANE", worker.pane.clone()), ("HF1_LOG", log.display().to_string()),
        ("HF1_PROTECT", std::process::id().to_string())];
    let (receipt, elapsed) = rig.send_with("worker", STUCK, &[], Some(&wrapper), &env);
    assert_scheduled(&receipt, "a pi worker");
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", "swallowed");
    let id = message_id(&receipt);
    // Wait for the press attempt that the wrapper turns into an executor death.
    let deadline = Instant::now() + CONCLUSION_BUDGET;
    while !log.with_extension("log.killed").exists() {
        assert!(Instant::now() < deadline,
            "rescue contract: the follow-up never attempted its one later submit through tmux; rescue={:?}",
            rig.rescue("worker", &id));
        std::thread::sleep(Duration::from_secs(1));
    }
    // The workspace's rescue runtime runs again (another eligible send), then the
    // interrupted record must read failed(interrupted) and never be pressed again.
    let (again, _) = rig.send_with("other", "hf1 second eligible send", &[], Some(&wrapper), &env);
    assert_physical(&again);
    let resumed = Instant::now();
    let conclusion = rig.conclusion("worker", &id, resumed, CONCLUSION_BUDGET);
    assert_eq!(conclusion.as_deref(), Some("failed(interrupted)"),
        "rescue contract (states and branches): an executor interrupted after recording the press and before the conclusion \
         leaves the record failed(interrupted)");
    let attempts = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
    assert_eq!(attempts, 2, "rescue contract: an interrupted record is never pressed again; key attempts={attempts}");
    assert_eq!(rig.enters("worker").len(), 1, "no key reached the interrupted recipient: {:?}", rig.enters("worker"));
    assert_eq!(rig.count("worker", "paste"), 1, "never re-typed");
    let notices = rig.leader_notices();
    assert!(notices.iter().filter(|n| n.contains(&format!("rescue failed for worker message {id}: interrupted"))).count() == 1,
        "rescue contract: failed(interrupted) sends exactly one leader notice; notices={notices:?}");
}

#[test]
fn rescue_stopping_the_team_reads_failed_stopped_without_notice_or_leftover_process() {
    let mut rig = Rig::new("stop");
    let worker = rig.spawn("worker", "pi", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let (receipt, elapsed) = rig.send("worker", STUCK, &[]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, "a pi worker");
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", "swallowed");
    let (stopped, _) = rig.cli(&["stop"], None, &[]);
    assert!(stopped.status.success(), "fixture: team stop: {}", String::from_utf8_lossy(&stopped.stdout));
    let id = message_id(&receipt);
    let conclusion = rig.conclusion("worker", &id, Instant::now(), Duration::from_secs(20));
    assert_eq!(conclusion.as_deref(), Some("failed(stopped)"),
        "rescue contract (boundary rules): stopping the team reclaims its open rescue as failed(stopped)");
    std::thread::sleep(Duration::from_secs(3));
    let ps = Command::new("ps").args(["-axo", "pid=,args="]).output().unwrap();
    let binary = env!("CARGO_BIN_EXE_team-agent");
    let root = rig.root.display().to_string();
    let left: Vec<String> = String::from_utf8_lossy(&ps.stdout).lines()
        .filter(|line| line.contains(binary) && line.contains(&root)).map(str::to_string).collect();
    assert!(left.is_empty(), "rescue contract (boundary rules): no rescue process is left after the stop: {left:#?}");
    while sent_at.elapsed() < CONCLUSION_BUDGET.min(Duration::from_secs(130)) {
        std::thread::sleep(Duration::from_secs(2));
    }
    assert!(rig.enters("worker").len() <= 1, "no later submit after a stop: {:?}", rig.enters("worker"));
    assert!(rig.leader_notices().is_empty(), "rescue contract: failed(stopped) does not notify the leader; {:?}",
        rig.leader_notices());
}

/// Preservation guards: ineligible recipients get no rescue field and no later key.
fn assert_no_rescue_ever(rig: &Rig, seat: &str, receipt: &Value, sent_at: Instant, why: &str, delivery_enters: usize) {
    assert_not_scheduled(receipt, why);
    while sent_at.elapsed() < CONCLUSION_BUDGET {
        std::thread::sleep(Duration::from_secs(2));
    }
    let enters = rig.enters(seat);
    assert_eq!(enters.len(), delivery_enters,
        "rescue contract (trigger and input): {why} is never rescued; no later submit may arrive; enters={enters:?}");
    assert!(rig.leader_notices().is_empty(), "no rescue notice for {why}: {:?}", rig.leader_notices());
}

#[test]
fn rescue_guard_leader_without_attributed_provider_attribution_is_never_rescued() {
    let cases: [(&str, Option<Value>); 3] =
        [("absent", None), ("null", Some(Value::Null)), ("generic", Some(json!("generic_external_cli")))];
    let mut runs = Vec::new();
    for (tag, attribution) in cases {
        let mut rig = Rig::new(&format!("lead-{tag}"));
        let leader = rig.spawn("leader", "claude", 1, None);
        let worker = rig.spawn("helper", "raw", 0, None);
        rig.write_state(&[(&worker, "codex")], Rig::leader_record(&leader, Some("claude"), attribution));
        let (receipt, _) = rig.send("leader", STUCK, &[]);
        let sent_at = Instant::now();
        assert_physical(&receipt);
        rig.delivered("leader", "swallowed");
        runs.push((tag, rig, receipt, sent_at));
    }
    for (tag, rig, receipt, sent_at) in &runs {
        assert_no_rescue_ever(rig, "leader", receipt, *sent_at,
            &format!("a leader whose provider_attribution is {tag}"), 1);
    }
}

#[test]
fn rescue_guard_mailbox_bare_and_out_of_scope_provider_sends_are_never_rescued() {
    // --mailbox: stored only, no physical attempt.
    let mut mailbox = Rig::new("mailbox");
    let worker = mailbox.spawn("worker", "pi", 1, None);
    let leader = mailbox.spawn("leader", "raw", 0, None);
    mailbox.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let (mailbox_receipt, _) = mailbox.send("worker", STUCK, &["--mailbox"]);
    let mailbox_at = Instant::now();
    // --bare: trusted native input to an eligible provider, still not a framed send.
    let mut bare = Rig::new("bare");
    let worker = bare.spawn("worker", "pi", 1, None);
    let leader = bare.spawn("leader", "raw", 0, None);
    bare.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let (bare_receipt, _) = bare.send("worker", "hf1 bare line", &["--bare"]);
    let bare_at = Instant::now();
    assert_eq!(bare_receipt["delivery"], "physical", "fixture: bare send is physical: {bare_receipt}");
    bare.delivered("worker", "swallowed");
    // A legacy provider outside pi/claude.
    let mut other = Rig::new("codex");
    let worker = other.spawn("worker", "pi", 1, None);
    let leader = other.spawn("leader", "raw", 0, None);
    other.write_state(&[(&worker, "codex")], Rig::leader_record(&leader, None, None));
    let (other_receipt, _) = other.send("worker", STUCK, &[]);
    let other_at = Instant::now();
    assert_physical(&other_receipt);
    assert_no_rescue_ever(&mailbox, "worker", &mailbox_receipt, mailbox_at, "a --mailbox send", 0);
    assert_no_rescue_ever(&bare, "worker", &bare_receipt, bare_at, "a --bare send", 1);
    assert_no_rescue_ever(&other, "worker", &other_receipt, other_at, "a legacy codex member", 1);
}

/// Fixture guard (green before and after the fix): the scripted composers draw
/// exactly the surfaces the runtime's own legacy readers report, so every
/// verdict above is about the rescue, not about the fixture.
#[test]
fn rescue_fixture_composers_read_as_the_runtime_readers_report_and_the_member_stops() {
    use team_agent_contract::contract::delivery::InputSurface;
    use team_agent_contract::providers::{claude, pi};
    let mut rig = Rig::new("fixture");
    let p = rig.spawn("pworker", "pi", 1, None);
    let c = rig.spawn("cworker", "claude", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&p, "pi"), (&c, "claude")], Rig::leader_record(&leader, None, None));
    let framed = format!("Team Agent message from operator:\n\n{STUCK}");
    for seat in [&p, &c] {
        let (receipt, _) = rig.send(&seat.name, STUCK, &[]);
        assert_physical(&receipt);
        rig.delivered(&seat.name, "swallowed");
    }
    std::thread::sleep(Duration::from_millis(300));
    let screen = rig.screen(&p.pane);
    assert_eq!(pi::interaction::surface(&screen), InputSurface::ComposerContainsPaste, "{screen}");
    assert_eq!(pi::interaction::composer_text(&screen).as_deref(), Some(framed.as_str()), "{screen}");
    let screen = rig.screen(&c.pane);
    assert_eq!(claude::interaction::inspect_legacy_composer(&screen),
        Some((InputSurface::ComposerContainsPaste, framed.clone())), "{screen}");
    rig.control("pworker", "busy");
    rig.control("cworker", "busy");
    std::thread::sleep(Duration::from_millis(300));
    let screen = rig.screen(&p.pane);
    assert_eq!(pi::interaction::composer_text(&screen), None, "pi busy editor is not an idle composer:\n{screen}");
    assert!(screen.contains("hf1 rescue witness"), "{screen}");
    let screen = rig.screen(&c.pane);
    assert_eq!(claude::interaction::inspect_legacy_composer(&screen).map(|(s, _)| s), Some(InputSurface::Busy), "{screen}");
    rig.control("pworker", "garble");
    std::thread::sleep(Duration::from_millis(300));
    let screen = rig.screen(&p.pane);
    assert_eq!(pi::interaction::surface(&screen), InputSurface::ShellOrUnknown, "{screen}");
    rig.control("cworker", "normal");
    rig.control("cworker", "clear");
    std::thread::sleep(Duration::from_millis(300));
    let screen = rig.screen(&c.pane);
    assert_eq!(claude::interaction::inspect_legacy_composer(&screen),
        Some((InputSurface::ComposerReady, String::new())), "{screen}");
    // A consumed submission leaves the text only above the editor.
    let mut done = Rig::new("fixture-consumed");
    let w = done.spawn("worker", "pi", 0, None);
    let l = done.spawn("leader", "raw", 0, None);
    done.write_state(&[(&w, "pi")], Rig::leader_record(&l, None, None));
    let (receipt, _) = done.send("worker", STUCK, &[]);
    assert_physical(&receipt);
    done.delivered("worker", "submitted");
    std::thread::sleep(Duration::from_millis(300));
    let screen = done.screen(&w.pane);
    assert_eq!(pi::interaction::surface(&screen), InputSurface::ComposerReady, "{screen}");
    assert!(screen.contains("hf1 rescue witness"), "{screen}");
    // The team stop the stopped case relies on works on this legacy fixture.
    let (stopped, _) = done.cli(&["stop"], None, &[]);
    assert!(stopped.status.success(), "fixture: team stop: {} {}",
        String::from_utf8_lossy(&stopped.stdout), String::from_utf8_lossy(&stopped.stderr));
    // The inbox read the stopped case polls still answers after the stop.
    let id = message_id(&receipt);
    assert!(done.inbox("worker").iter().any(|m| contains_string(m, &id)), "fixture: inbox read after stop");
}
