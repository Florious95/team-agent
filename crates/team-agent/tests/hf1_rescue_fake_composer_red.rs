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
//!
//! A Pi worker may notify the leader only after its one later submit actually
//! failed. A busy-looking row, interrupted executor or failed mode cancellation
//! cannot establish that. A user turn matching Pi's trimmed submission wins
//! even when the user has recalled the exact same message in the editor.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(unix)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[path = "support/direct_fixture.rs"]
mod direct_fixture;
#[path = "send/input_sources.rs"]
mod send_input_sources;

/// Rescue contract (#572): checks begin at 90 s with one conclusion within
/// 120 s, plus CLI/scheduling slack.
const CONCLUSION_BUDGET: Duration = Duration::from_secs(140);
/// The earliest a later submit may land: the follow-up checks at about 90 s.
const EARLIEST_LATER_SUBMIT: Duration = Duration::from_secs(89);
/// The latest a later submit may land: the conclusion is reached within 120 s.
const LATEST_LATER_SUBMIT: Duration = Duration::from_secs(125);
const TEAM: &str = "alpha";
const GENERATION: &str = "hf1-rescue-generation-1";

/// Scripted composer. argv: root seat dialect(pi|claude|raw, optionally `-wrap` or `-fill`) swallow [prefill].
/// A `-wrap` dialect soft-wraps the input box as the real editors do: Pi wraps at 80 columns and shows at most
/// six rows, scrolling the top ones away under a `─── ↑ N more ───` ruler (Pi 1.7/1.8); Claude wraps at 76
/// columns after the `❯ ` prompt and grows the box.
/// A `-fill` Pi dialect draws a status row exactly as wide as the pane directly above the editor's top ruler,
/// with no line break between them: the terminal's own line wrap moves the ruler to the next row, so tmux marks
/// the status row as wrapped (a plain capture shows two rows; `capture-pane -J` joins them into one).
/// Control file `<root>/<seat>.ctl` (one word, re-read when its content changes):
/// `busy`, `normal`, `clear` (the user empties the box), `garble` (no editor drawn),
/// `draft:<text>` (the box now holds another draft, for example a folded paste capsule).
const FAKE_COMPOSER: &str = r#"
import hashlib, json, os, select, signal, sys, time, tty
from pathlib import Path
signal.alarm(420)  # bounded lifetime even if the owning test never drops
import textwrap
root, seat, dialect, swallow = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
wrap, fill = dialect.endswith("-wrap"), dialect.endswith("-fill")
dialect = dialect.split("-")[0]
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
st = dict(input=prefill, history=[], mode="normal", enters=0, edited=0)
editor = Path(root) / ".team/runtime/pi/alpha" / seat
last_probe = None
RULE = "─" * 100
def render():
    if dialect == "raw":
        return
    if st["mode"] == "garble":
        lines = [" fake agent screen without any editor", " " + st["input"].replace("\n", " "), " ..."]
    elif st["mode"] == "menu":
        lines = [RULE, "Scope: all | scoped", "tab scope (all/scoped)", ">", "→ ✓ fake-model",
                 "  Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel", RULE, " fake-model"]
    elif dialect == "pi":
        lines = [" pi fake 1.8.0"] + ["  " + h for h in st["history"]] + [""]
        if st["mode"] == "busy":
            lines.append("⠋ Working... (esc to interrupt)")
        rows = rows_of(st["input"], 80)
        hidden = max(0, len(rows) - 6) if wrap else 0
        top = RULE if not hidden else "─" * 40 + " ↑ %d more " % hidden + "─" * 40
        if fill:
            status = " fake status row, as wide as the pane "
            top = status + "." * (os.get_terminal_size(1).columns - len(status)) + top
        lines.append(top)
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
        if word in ("clear", "recall", "braille") or word.startswith("draft:"):
            st["edited"] = time.time_ns() // 1_000_000
        if word == "clear":
            st["input"] = ""
            ev("cleared")
        elif word in ("recall", "braille"):
            st["input"] = "\n".join(st["history"]).strip()
            st["history"].append("⠋" if word == "braille" else "OK")
            ev("mode", mode=word)
        elif word.startswith("draft:"):
            st["input"] = word[6:]
            ev("draft", text=st["input"])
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
        if st["mode"] == "offline":
            ev("unanswered")
            continue
        text = st["input"]
        result = dict(name=probe.name, generation=(editor / "editor-submit-ready").read_text(),
                      digest=hashlib.sha256(text.strip().encode()).hexdigest(), empty=not text,
                      editedAt=st["edited"], idle=st["mode"] != "busy", selecting=st["mode"] == "menu")
        tmp = editor / "observation.tmp"
        tmp.write_text(json.dumps(result))
        tmp.replace(editor / "editor-observation")
        ev("observed")
"#;

/// Scripted `tmux` on PATH. Interrupted case (`HF1_PANE`): it forwards everything,
/// counts key presses sent to one pane, and on the second one (the later
/// submit) kills the nearest `team-agent` ancestor instead of forwarding it —
/// the executor dies after recording the press intent and before any key lands.
/// Copy-mode case (`HF1_REFUSE_PANE`): a copy-mode command (`send-keys -X`) aimed
/// at that pane fails, as tmux does when the mode cannot be cancelled.
const TMUX_INTERRUPTER: &str = r#"#!/usr/bin/env python3
import fcntl, json, os, subprocess, sys, time
PANE, LOG, PROTECT = os.environ.get("HF1_PANE", ""), os.environ.get("HF1_LOG", ""), int(os.environ.get("HF1_PROTECT", "0"))
REFUSE = os.environ.get("HF1_REFUSE_PANE", "")
REAL = open(os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "real-tmux")).read().strip()
args = sys.argv[1:]
def aimed(pane=PANE):
    return any(a == "-t" and i + 1 < len(args) and pane and args[i + 1].endswith(pane) for i, a in enumerate(args))
# The initial paste and Enter must use unmodified tmux. Arm only after delivery.
fault_path = os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "fault")
if os.path.isfile(fault_path):
    fault, pane = open(fault_path).read().split()
    def record(event):
        with open(fault_path + ".events", "a") as out:
            out.write(event + "\n")
    if aimed(pane) and "display-message" in args and '#{pane_in_mode}' in args:
        first = not os.path.exists(fault_path + ".events")
        record("probe")
        if fault == "invalid" or (fault == "transient" and first):
            print("private-invalid-mode")
            sys.exit(0)
        if fault == "unavailable":
            sys.stderr.write("private-probe-diagnostic\n")
            sys.exit(1)
        if fault == "timeout":
            os.execv(REAL, [REAL, *args[:2], "wait-for", "probe-never-released"])
    if aimed(pane) and "send-keys" in args:
        record("cancel" if "-X" in args else "key")
        if fault == "slow-key" and "Enter" in args:
            # Hold the actual key command past a sample, well inside the native timeout.
            try:
                subprocess.run([REAL, *args[:2], "wait-for", "held-key"], timeout=1.25, check=True)
            except subprocess.TimeoutExpired:
                record("released")
if REFUSE and "send-keys" in args and "-X" in args and aimed(REFUSE):
    with open(os.path.join(os.path.dirname(os.path.abspath(sys.argv[0])), "refused.log"), "a") as out:
        out.write(json.dumps({"t": time.time(), "args": args}) + "\n")
    sys.stderr.write("fixture: copy mode cannot be cancelled\n")
    sys.exit(1)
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
    /// The seat's own native session, once session capture has recorded it on the seat row.
    session: Option<NativeSession>,
    /// Pi: the session id its launch command names.
    launch_session: String,
}

/// A provider's own session file, written where and how the provider writes it (Pi: `~/.pi/agent/sessions`,
/// Claude Code: `~/.claude/projects`, both under the HOME the CLI runs with), and recorded on the seat row
/// as session capture records it (`session_id`, `rollout_path`, `captured_at`, `captured_via`).
#[derive(Clone, Debug)]
struct NativeSession {
    provider: String,
    id: String,
    path: PathBuf,
    cwd: String,
}

fn fake_uuid() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
    format!("{:08x}-{:04x}-4000-8000-{:012x}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed) & 0xffff,
        nanos & 0xffff_ffff_ffff)
}

impl NativeSession {
    fn create(root: &Path, provider: &str, launch_session: &str) -> Self {
        let id = if provider == "pi" { launch_session.to_string() } else { fake_uuid() };
        let cwd = root.display().to_string();
        let home = root.join("home");
        let now = chrono::Utc::now();
        let path = if provider == "pi" {
            let dir = format!("--{}--", cwd.trim_start_matches('/').replace(['/', '\\', ':'], "-"));
            home.join(".pi/agent/sessions").join(dir).join(format!("{}_{id}.jsonl", now.format("%Y-%m-%dT%H-%M-%S-%3fZ")))
        } else {
            let dir: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
            home.join(".claude/projects").join(dir).join(format!("{id}.jsonl"))
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let session = Self { provider: provider.into(), id, path, cwd };
        if provider == "pi" {
            session.append(&json!({"type": "session", "version": 3, "id": session.id, "timestamp": now.to_rfc3339(),
                "cwd": session.cwd}));
        }
        session
    }

    fn row(&self) -> Value {
        json!({"session_id": self.id, "rollout_path": self.path.display().to_string(),
            "captured_at": chrono::Utc::now().to_rfc3339(), "captured_via": "fs_watch"})
    }

    fn append(&self, entry: &Value) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&self.path).unwrap();
        writeln!(file, "{entry}").unwrap();
    }

    /// One user turn carrying `text` at `at`, followed by the model's reply, as the provider records them.
    fn turn(&self, text: &str, reply: &str, at: chrono::DateTime<chrono::Utc>) {
        let later = at + chrono::Duration::seconds(2);
        let (user, assistant) = (fake_uuid(), fake_uuid());
        if self.provider == "pi" {
            let short = |id: &str| id.replace('-', "")[8..16].to_string();
            let (user, assistant) = (short(&user), short(&assistant));
            self.append(&json!({"type": "message", "id": user, "parentId": null, "timestamp": at.to_rfc3339(),
                "message": {"role": "user", "content": [{"type": "text", "text": text}], "timestamp": at.timestamp_millis()}}));
            self.append(&json!({"type": "message", "id": assistant, "parentId": user, "timestamp": later.to_rfc3339(),
                "message": {"role": "assistant", "content": [{"type": "text", "text": reply}], "provider": "fake",
                    "model": "fake-model", "stopReason": "stop", "timestamp": later.timestamp_millis()}}));
        } else {
            let common = |kind: &str, uuid: &str, parent: Value, when: chrono::DateTime<chrono::Utc>, message: Value| json!({
                "parentUuid": parent, "isSidechain": false, "userType": "external", "cwd": self.cwd,
                "sessionId": self.id, "version": "2.1.0", "gitBranch": "", "type": kind, "message": message,
                "uuid": uuid, "timestamp": when.to_rfc3339(),
            });
            self.append(&common("user", &user, Value::Null, at, json!({"role": "user", "content": text})));
            self.append(&common("assistant", &assistant, json!(user), later, json!({"id": "msg_fake", "type": "message",
                "role": "assistant", "model": "fake-model", "content": [{"type": "text", "text": reply}],
                "stop_reason": "end_turn"})));
        }
    }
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
        let launch_session = fake_uuid();
        let command = self.composer_command(name, dialect, swallow, prefill, &launch_session);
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
        Seat { name: name.into(), pid: self.pane_pid(&pane), pane, spawned_at, session: None, launch_session }
    }

    fn composer_command(&self, name: &str, dialect: &str, swallow: u32, prefill: Option<&str>, session: &str) -> String {
        let host = if dialect.starts_with("pi") { direct_fixture::pi_host(session) } else { String::new() };
        let mut command = format!("exec {host}python3 '{}' '{}' '{name}' {dialect} {swallow}", self.script.display(), self.root.display());
        if let Some(prefill) = prefill {
            let path = self.root.join(format!("{name}.prefill"));
            std::fs::write(&path, prefill).unwrap();
            command = format!("exec {host}python3 '{}' '{}' '{name}' {dialect} {swallow} \"$(cat '{}')\"",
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
    fn write_state(&self, agents: &[(&Seat, &str)], mut leader: Value) {
        if leader["provider"] == "pi" { 
            // What a lease records on every leader.
            leader["tmux_socket"] = json!(self.socket);
            leader["owner_epoch"] = json!(1);
            leader["leader_session_uuid"] = json!(fake_uuid());
        }
        let mut roster = serde_json::Map::new();
        for (seat, provider) in agents {
            let mut row = json!({
                "provider": provider, "status": "running", "pane_id": seat.pane,
                "pane_pid": seat.pid, "window": seat.name, "spawned_at": seat.spawned_at,
            });
            if *provider == "pi" {
                let dir = self.root.join(".team/runtime/pi").join(TEAM).join(&seat.name);
                std::fs::create_dir_all(&dir).unwrap();
                let generation = fake_uuid();
                std::fs::write(dir.join("editor-submit-ready"), &generation).unwrap();
                row["pi_editor_generation"] = json!(generation);
                // The launch plan's session, until session capture records it.
                row["_pending_session_id"] = json!(seat.launch_session);
            }
            if let Some(session) = &seat.session {
                row.as_object_mut().unwrap().extend(session.row().as_object().unwrap().clone());
            }
            roster.insert(seat.name.clone(), row);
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
        if provider == Some("pi") { record["session_id"] = json!(seat.launch_session); }
        if let Some(attribution) = attribution { record["provider_attribution"] = attribution; }
        record
    }

    /// The operator's CLI, isolated from the caller: a cleared environment (no TMUX,
    /// TMUX_PANE or TEAM_AGENT_* identity), a private HOME and the workspace as cwd.
    fn operator_command(&self, binary: &str, path_prefix: Option<&Path>) -> Command {
        let home = self.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let path = path_prefix.map_or(path.clone(), |prefix| format!("{}:{path}", prefix.display()));
        let mut command = Command::new(binary);
        command.env_clear().env("PATH", path).env("HOME", &home).env("TMPDIR", std::env::temp_dir())
            .env("LANG", "en_US.UTF-8").current_dir(&self.root);
        for key in ["USER", "TEAM_AGENT_TEST_TMP"] {
            if let Some(value) = std::env::var_os(key) { command.env(key, value); }
        }
        command
    }

    fn cli(&self, args: &[&str], path_prefix: Option<&Path>, extra_env: &[(&str, String)]) -> (std::process::Output, Duration) {
        let mut command = self.operator_command(env!("CARGO_BIN_EXE_team-agent"), path_prefix);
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
        let mut args = vec!["send", "--detail", seat, content];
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
        value["messages"].as_array().unwrap_or_else(|| panic!("fixture: cannot read {seat} inbox: {value}")).clone()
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
        let wanted = if word == "clear" { "cleared" } else if word.starts_with("draft:") { "draft" } else { "mode" };
        while !self.events(seat).iter().any(|e| e["ev"] == wanted && (wanted != "mode" || e["mode"] == word)) {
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

    /// Session capture has recorded the seat's native session (call before `write_state`).
    fn capture_session(&self, seat: &mut Seat, provider: &str) {
        seat.session = Some(NativeSession::create(&self.root, provider, &seat.launch_session));
    }

    /// The exact text the delivery pasted into the seat's input box.
    fn pasted(&self, seat: &str) -> String {
        let events = self.events(seat);
        let pastes: Vec<&Value> = events.iter().filter(|e| e["ev"] == "paste").collect();
        assert_eq!(pastes.len(), 1, "fixture: {seat} got exactly one paste: {events:?}");
        pastes[0]["text"].as_str().unwrap().to_string()
    }

    /// The seat publishes a message to the leader, as its `report_result` / `send_message` tools do:
    /// a result envelope when `task_id` is given, otherwise a plain message.
    fn publish(&self, sender: &str, task_id: Option<&str>, content: &str) -> Value {
        let presentation = team_agent::messaging::presentation::PresentationRequest::default();
        let envelope = task_id.map(|task| json!({
            "agent_id": sender, "task_id": task, "status": "done", "summary": content,
            "schema_version": "result_envelope_v1", "presentation": presentation,
        }));
        let receipt = team_agent::station::send::execute(
            team_agent::station::send::Request {
                workspace: &self.root, team: Some(TEAM), to: "leader", content, task_id, message_id: None,
                presentation: &presentation, mailbox: false, envelope: envelope.as_ref(),
            },
            team_agent::station::send::Authority::Seat { sender, team: TEAM },
        )
        .unwrap_or_else(|error| panic!("fixture: {sender} could not publish to the leader: {error}"));
        assert!(self.inbox("leader").iter().any(|m| contains_string(m, content)),
            "fixture: the leader inbox holds {sender}'s message: {receipt}");
        receipt
    }

    /// A scripted `tmux` (`TMUX_INTERRUPTER`) in its own directory, to put first on the CLI's PATH.
    fn tmux_wrapper(&self) -> PathBuf {
        let wrapper = self.root.join("wrapper");
        std::fs::create_dir(&wrapper).unwrap();
        let real = Command::new("sh").args(["-c", "command -v tmux"]).output().unwrap();
        std::fs::write(wrapper.join("real-tmux"), String::from_utf8_lossy(&real.stdout).trim()).unwrap();
        std::fs::write(wrapper.join("tmux"), TMUX_INTERRUPTER).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(wrapper.join("tmux"), std::fs::Permissions::from_mode(0o755)).unwrap();
        wrapper
    }
}

/// Holds every per-pane input lock that sends from a CLI run with `TMPDIR=<tmp>` created, exactly as a
/// concurrent send to the same pane holds it while it types (an exclusive lock on the pane's lock file).
fn hold_input_locks(tmp: &Path) -> Vec<std::fs::File> {
    let mut held = Vec::new();
    for dir in std::fs::read_dir(tmp).unwrap().flatten() {
        if !dir.file_name().to_string_lossy().starts_with("team-agent-input-") { continue; }
        for lock in std::fs::read_dir(dir.path()).unwrap().flatten() {
            let file = std::fs::OpenOptions::new().read(true).write(true).open(lock.path()).unwrap();
            file.try_lock().unwrap_or_else(|e| panic!("fixture: could not take the input lock {:?}: {e:?}", lock.path()));
            held.push(file);
        }
    }
    assert!(!held.is_empty(), "fixture: the send left no input lock file under {}", tmp.display());
    held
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
    find_field(value, "rescue")
}

fn find_field(value: &Value, key: &str) -> Option<String> {
    match value {
        Value::Object(map) => map.get(key).and_then(Value::as_str).map(str::to_string)
            .or_else(|| map.values().find_map(|item| find_field(item, key))),
        Value::Array(items) => items.iter().find_map(|item| find_field(item, key)),
        _ => None,
    }
}

/// A notice requires more than a failure label. The caller supplies the positive witness.
fn assert_notices(rig: &Rig, recipient: &str, id: &str, verdict: &str, expect_notice: bool) {
    let notices = rig.leader_notices();
    if expect_notice {
        let reason = &verdict["failed(".len()..verdict.len() - 1];
        let text = format!("rescue failed for {recipient} message {id}: {reason}");
        assert!(notices.len() == 1 && notices[0].contains(&text),
            "rescue contract (states and branches / expected output): {verdict} sends exactly one leader notice `{text}`; \
             notices={notices:?}");
    } else {
        assert!(notices.is_empty(), "{verdict} must be silent; notices={notices:?}");
    }
}

/// Rescue contract (Issue #590, expected output): an `unconfirmed(<reason>)` record carries a short
/// `rescue_detail` sub-reason in `team-agent inbox <seat> --json`; no verdict's detail ever holds pane
/// contents or message text.
fn assert_detail(rig: &Rig, seat: &str, id: &str, verdict: &str, private: &[&str]) {
    let record = rig.inbox(seat).into_iter().find(|m| contains_string(m, id)).unwrap_or(Value::Null);
    let detail = find_field(&record, "rescue_detail");
    if verdict.starts_with("unconfirmed(") {
        assert!(detail.as_deref().is_some_and(|d| !d.trim().is_empty() && d.chars().count() <= 120),
            "rescue contract (expected output): {verdict} records a short rescue_detail sub-reason, visible in inbox --json; \
             record={record}");
    }
    if let Some(detail) = detail {
        for text in private.iter().chain(&["Team Agent message", "fake agent screen", "───"]) {
            assert!(!detail.contains(text),
                "rescue contract (expected output): rescue_detail never holds pane contents or message text ({text:?}); \
                 rescue_detail={detail:?}");
        }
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
    let provider = dialect.split('-').next().unwrap();
    let (recipient, seat) = if as_leader {
        let leader = rig.spawn("leader", dialect, 1, None);
        let helper = rig.spawn("helper", "raw", 0, None);
        rig.write_state(&[(&helper, "codex")],
            Rig::leader_record(&leader, Some(provider), Some(json!("attributed"))));
        ("leader", leader)
    } else {
        let worker = rig.spawn("worker", dialect, 1, None);
        let leader = rig.spawn("leader", "raw", 0, None);
        rig.write_state(&[(&worker, provider)], Rig::leader_record(&leader, None, None));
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

/// Rescue contract (states and branches, step 2, Issue #590): the check reads the pane with the same capture
/// form as the delivery path's own screen readers, which keep each terminal row (no joining of wrapped rows).
/// A status row as wide as the pane, wrapped by the terminal onto the editor's top ruler, does not hide a
/// paste that the delivery itself read: the stuck message still gets exactly one later Enter.
#[test]
fn rescue_pi_message_under_a_full_width_status_row_is_read_as_the_delivery_reads_it_and_gets_its_one_later_enter() {
    stuck_then_submitted("pi-fill", false);
}

/// A realistic task: one paragraph longer than any editor row.
const LONG_TASK: &str = "hf1 rescue wrap witness: read the release checklist in docs/release.md and follow it \
    strictly. Your background requirement is in src/a.ts and notes/b.md. Work inside the scratch folder in \
    read-only mode (do not edit any files). Run step 1 following the CLI playbook, apply the admission gate and \
    scannable format strictly, and send only your compliant frontstage output back to the leader.";
/// Wraps to two editor rows: with the two framing rows it still fits Pi's six-row box.
const WRAPPED_TASK: &str = "hf1 rescue wrap witness: read the release checklist in docs/release.md and follow it \
    strictly, then send only your compliant frontstage output back to the leader.";

fn wrapped_stuck_message(dialect: &str, provider: &str, task: &str) {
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
    if task.lines().count() == 24 {
        let before = rig.screen(&worker.pane);
        assert!(before.contains("↑ ") && before.contains(" more "), "not scrolled: {before}");
    }
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    std::thread::sleep(Duration::from_secs(5));
    let enters = rig.enters("worker");
    let screen = rig.screen(&worker.pane);
    assert_eq!(conclusion.as_deref(), Some("submitted"),
        "an unchanged {provider} paste needs one later submit even when scrolled; enters={enters:?}; screen=\n{screen}");
    assert_eq!(rig.count("worker", "paste"), 1, "rescue contract (boundary rules): never re-typed");
    assert_eq!(rig.count("worker", "escape") + rig.count("worker", "ctrl_c"), 0, "no Escape or Ctrl-C");
    assert_eq!(enters.len(), 2, "one delivery Enter and exactly one rescue Enter: {enters:?}");
    assert_eq!(enters[1]["action"], "submitted");
    assert_eq!(enters[1]["input"], rig.pasted("worker"), "submit the entire original paste");
    let later = Duration::from_secs_f64(enters[1]["t"].as_f64().unwrap() - enters[0]["t"].as_f64().unwrap());
    assert!((EARLIEST_LATER_SUBMIT..=LATEST_LATER_SUBMIT).contains(&later), "later submit at {later:?}");
    assert_notices(&rig, "worker", &id, "submitted", false);
}

#[test]
fn rescue_pi_message_wrapped_across_editor_rows_still_gets_its_one_later_enter() {
    wrapped_stuck_message("pi-wrap", "pi", WRAPPED_TASK);
}

#[test]
fn rescue_pi_scrolled_24_line_task_with_trailing_lf_gets_one_later_enter() {
    let task: String = (1..=24).map(|n| format!("line {n}: wrap witness\n")).collect();
    wrapped_stuck_message("pi-wrap", "pi", &task);
}

#[test]
fn rescue_claude_message_wrapped_across_composer_rows_still_gets_its_one_later_enter() {
    wrapped_stuck_message("claude-wrap", "claude", LONG_TASK);
}

/// Eligible worker; `prepare` changes the world after the delivery (whose Enter is swallowed when `swallow` > 0).
/// Only Claude retains its original busy notice policy.
fn stuck_then(tag: &str, dialect: &str, swallow: u32, expected: &str, prepare: impl FnOnce(&mut Rig, &Seat)) {
    stuck_then_with(tag, dialect, swallow, false, &[], expected, |rig, seat| prepare(rig, seat));
}

/// As `stuck_then`. `session`: session capture has recorded the worker's native session on its seat row.
/// `flags`: extra `send` flags.
fn stuck_then_with(tag: &str, dialect: &str, swallow: u32, session: bool, flags: &[&str], expected: &str,
    prepare: impl FnOnce(&mut Rig, &Seat)) {
    let mut rig = Rig::new(tag);
    let mut worker = rig.spawn("worker", dialect, swallow, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    if session { rig.capture_session(&mut worker, dialect); }
    rig.write_state(&[(&worker, dialect)], Rig::leader_record(&leader, None, None));
    let (receipt, elapsed) = rig.send("worker", STUCK, flags);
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
    if expected == "submitted" {
        assert!(enters.len() == 2 && enters[1]["action"] == "submitted",
            "rescue contract (states and branches): submitted is exactly one later Enter on the waiting paste; enters={enters:?}");
    } else {
        assert_eq!(enters.len(), 1,
            "rescue contract (states and branches): {expected} sends no key at all; enters={enters:?}");
    }
    assert_eq!(rig.count("worker", "paste"), 1, "rescue contract (boundary rules): never re-typed");
    assert_eq!(rig.count("worker", "escape") + rig.count("worker", "ctrl_c"), 0, "no Escape or Ctrl-C");
    assert_notices(&rig, "worker", &id, expected, dialect == "claude" && expected == "failed(busy)");
    assert_detail(&rig, "worker", &id, expected, &[STUCK]);
    if rig.events("worker").iter().any(|e| e["mode"] == "offline") {
        assert!(rig.count("worker", "unanswered") >= 2, "recheck a missing native observation");
        assert_eq!(rig.count("worker", "observed"), 0);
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

/// M42: an empty box does not say whether the text was consumed or lost. A legacy Claude seat therefore
/// reads unconfirmed, while every other recipient's readable empty box still reads `not_needed`.
#[test]
fn rescue_cleared_claude_composer_reads_unconfirmed_and_sends_no_key() {
    stuck_then("cleared-claude", "claude", 1, "unconfirmed(empty_composer)", |rig, _| rig.control("worker", "clear"));
}

#[test]
fn rescue_cleared_input_box_of_an_attributed_pi_leader_still_reads_not_needed() {
    let mut rig = Rig::new("cleared-lead");
    let leader = rig.spawn("leader", "pi", 1, None);
    let helper = rig.spawn("helper", "raw", 0, None);
    rig.write_state(&[(&helper, "codex")], Rig::leader_record(&leader, Some("pi"), Some(json!("attributed"))));
    let (receipt, _) = rig.send("leader", STUCK, &[]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, "an attributed Pi leader");
    rig.delivered("leader", "swallowed");
    rig.control("leader", "clear");
    let conclusion = rig.conclusion("leader", &message_id(&receipt), sent_at, CONCLUSION_BUDGET);
    assert_eq!(conclusion.as_deref(), Some("not_needed"), "events={:?}", rig.events("leader"));
    assert!(rig.enters("leader").len() == 1 && rig.count("leader", "paste") == 1, "{:?}", rig.events("leader"));
}

#[test]
fn rescue_pi_different_input_is_never_submitted() {
    stuck_then("different", "pi", 1, "not_needed", |rig, _| rig.control("worker", "draft:a private draft"));
}

#[test]
fn rescue_pi_temporary_obstruction_at_first_check_is_revisited_before_deadline() {
    stuck_then("transient", "pi", 1, "submitted", |rig, _| {
        rig.control("worker", "garble");
        std::thread::sleep(Duration::from_secs(97));
        rig.control("worker", "normal");
    });
}

#[test]
fn rescue_pi_busy_surface_alone_never_notifies_the_leader() {
    obstructed_pi("busy");
}

#[test]
fn rescue_pi_model_picker_is_never_confirmed_and_never_pages_the_leader() {
    obstructed_pi("menu");
}

fn obstructed_pi(mode: &str) {
    let mut rig = Rig::new(mode);
    let worker = rig.spawn("worker", "pi", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let (receipt, _) = rig.send("worker", STUCK, &[]);
    assert_scheduled(&receipt, "Pi");
    rig.delivered("worker", "swallowed");
    rig.control("worker", mode);
    let id = message_id(&receipt);
    let verdict = rig.conclusion("worker", &id, Instant::now(), CONCLUSION_BUDGET).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    if mode == "menu" {
        assert_eq!(rig.enters("worker").len(), 1, "do not select a model");
        assert_eq!(rig.count("worker", "escape") + rig.count("worker", "ctrl_c"), 0, "do not close the picker");
    }
    assert_ne!(verdict, "scheduled");
    assert_ne!(verdict, "submitted");
    assert_notices(&rig, "worker", &id, &verdict, false);
}

fn consumed_pi_draft(mode: &str, ending: &str) {
    let mut rig = Rig::new(mode);
    let mut worker = rig.spawn("worker", "pi", 0, None);
    rig.capture_session(&mut worker, "pi");
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let (receipt, _) = rig.send("worker", &format!("{STUCK}{ending}"), &[]);
    assert_scheduled(&receipt, "Pi");
    rig.delivered("worker", "submitted");
    let pasted = rig.pasted("worker");
    assert!(pasted.ends_with(&format!("{STUCK}{ending}")), "delivery changed the original text");
    let reply = if mode == "braille" { "⠋" } else { "OK" };
    worker.session.as_ref().unwrap().turn(pasted.trim(), reply, chrono::Utc::now());
    rig.control("worker", mode);
    let id = message_id(&receipt);
    let verdict = rig.conclusion("worker", &id, Instant::now(), CONCLUSION_BUDGET);
    std::thread::sleep(Duration::from_secs(3));
    let enters = rig.enters("worker");
    let inbox = rig.inbox("leader");
    assert!(verdict.as_deref() == Some("not_needed(consumed)") && enters.len() == 1 && inbox.is_empty(),
        "a recalled, answered Pi user turn must not run twice or page the leader: {verdict:?}, {enters:?}, {inbox:?}");
    assert_eq!(rig.count("worker", "paste"), 1);
}

#[test]
fn rescue_pi_answered_recalled_draft_without_lf_is_untouched() {
    consumed_pi_draft("recall", "");
}

#[test]
fn rescue_pi_answered_trimmed_lf_recalled_draft_is_not_executed_twice() {
    consumed_pi_draft("recall", "\n");
}

#[test]
fn rescue_pi_answered_trimmed_lf_with_braille_output_is_not_a_busy_alert() {
    consumed_pi_draft("braille", "\n");
}

#[test]
fn rescue_busy_claude_recipient_reads_failed_busy_and_sends_no_key() {
    stuck_then("busy-claude", "claude", 1, "failed(busy)", |rig, _| rig.control("worker", "busy"));
}

#[test]
fn rescue_unreadable_surface_reads_silent_unconfirmed_surface_unreadable_and_sends_no_key() {
    stuck_then("garble", "pi", 1, "unconfirmed(surface_unreadable)", |rig, _| rig.control("worker", "garble"));
}

#[test]
fn rescue_gone_pane_reads_silent_unconfirmed_pane_gone() {
    stuck_then("gone", "pi", 1, "unconfirmed(pane_gone)", |rig, worker| {
        assert!(rig.tmux(&["kill-pane", "-t", &worker.pane]).status.success(), "fixture: kill-pane");
    });
}

/// Rescue contract (states and branches, step 1, Issue #590): the recipient's own recorded native session holds a
/// user turn carrying this message after the submit, so it was consumed: `not_needed(consumed)`, decided before
/// any pane read, with no key and no leader notice. The reported case: the message became the user turn right
/// after delivery and was answered; at the check the recipient's screen cannot be read.
#[test]
fn rescue_pi_message_consumed_as_a_native_user_turn_reads_not_needed_consumed_even_on_an_unreadable_screen() {
    stuck_then_with("consumed-pi", "pi", 0, true, &[], "not_needed(consumed)", |rig, worker| {
        worker.session.as_ref().unwrap().turn(&rig.pasted("worker"), "ready", chrono::Utc::now());
        rig.control("worker", "garble");
    });
}

/// Step 1 as above for Claude Code; the seat then finished and exited, so its pane is gone at the check.
#[test]
fn rescue_claude_message_consumed_as_a_native_user_turn_reads_not_needed_consumed_after_the_seat_exited() {
    stuck_then_with("consumed-claude", "claude", 0, true, &[], "not_needed(consumed)", |rig, worker| {
        worker.session.as_ref().unwrap().turn(&rig.pasted("worker"), "ready", chrono::Utc::now());
        assert!(rig.tmux(&["kill-pane", "-t", &worker.pane]).status.success(), "fixture: kill-pane");
    });
}

/// Step 1, the second kind of evidence: the recipient has published a result carrying this message's `task_id`
/// after the submit. The message is consumed even though its paste still shows in an idle input box: the check
/// decides before reading the pane and never presses a key on a consumed message.
#[test]
fn rescue_message_answered_by_a_result_with_its_task_id_reads_not_needed_consumed_and_sends_no_key() {
    stuck_then_with("consumed-task", "pi", 1, false, &["--task", "rescue-task-1"], "not_needed(consumed)", |rig, _| {
        rig.publish("worker", Some("rescue-task-1"), "rescue witness result: ready");
    });
}

/// Preservation guard for step 1 (green before and after the fix): any other later message from the recipient is
/// not evidence, since it may answer an earlier message. Neither is a user turn with other text, a user turn with
/// the same text from before this submit, nor a result for another task. The stuck message is still submitted.
#[test]
fn rescue_guard_unrelated_turns_and_replies_are_not_evidence_that_the_message_was_consumed() {
    stuck_then_with("unrelated", "pi", 1, true, &["--task", "rescue-task-2"], "submitted", |rig, worker| {
        let session = worker.session.as_ref().unwrap();
        session.turn(&rig.pasted("worker"), "ready", chrono::Utc::now() - chrono::Duration::minutes(10));
        session.turn("Team Agent message from operator:\n\nan earlier, unrelated task", "done", chrono::Utc::now());
        // Pi strips the outside of the entire input, not whitespace inside the message.
        session.turn(&rig.pasted("worker").replace("witness:", "witness:  "), "other", chrono::Utc::now());
        rig.publish("worker", Some("rescue-task-1"), "rescue witness result for another task");
        rig.publish("worker", None, "rescue witness progress note without a task");
    });
}

/// The screen shows a different paste capsule, but the native editor cannot
/// expand it. No response is not permission to submit or to notify the leader.
#[test]
fn rescue_pi_folded_capsule_without_native_response_stays_unconfirmed_and_silent() {
    stuck_then("capsule-pi", "pi", 0, "unconfirmed(surface_unreadable)", |rig, _| {
        rig.control("worker", "draft:[paste #2 +12 lines]");
        rig.control("worker", "offline");
    });
}

/// As above while the recipient is busy: an unproven capsule is never `failed(busy)` (which notifies the leader).
#[test]
fn rescue_folded_capsule_in_a_busy_composer_reads_silent_unconfirmed_folded_paste_never_failed_busy() {
    stuck_then("capsule-claude", "claude", 0, "unconfirmed(folded_paste)", |rig, _| {
        rig.control("worker", "draft:[Pasted text #2 +12 lines]");
        rig.control("worker", "busy");
    });
}

/// The input lock as a concurrent send to the same pane holds it, from right after the delivery until
/// `release_at` after the send (or until the conclusion).
fn input_lock_held(tag: &str, release_at: Option<Duration>, expected: &str) {
    let mut rig = Rig::new(tag);
    let worker = rig.spawn("worker", "pi", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    // This case's own temporary directory, so the input lock files under it are this case's alone.
    let tmp = rig.root.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let (receipt, elapsed) = rig.send_with("worker", STUCK, &[], None, &[("TMPDIR", tmp.display().to_string())]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, "a pi worker");
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", "swallowed");
    let id = message_id(&receipt);
    let locks = hold_input_locks(&tmp);
    let conclusion = if let Some(release_at) = release_at {
        while sent_at.elapsed() < release_at { std::thread::sleep(Duration::from_secs(1)); }
        let waiting = rig.rescue("worker", &id);
        assert_eq!(waiting.as_deref(), Some("scheduled"),
            "rescue contract (states and branches, step 2): while a concurrent send holds the input lock, the check retries \
             within the 120 s window instead of concluding at once; rescue {:?} after {:?}", waiting, sent_at.elapsed());
        drop(locks);
        rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET)
    } else {
        let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
        drop(locks);
        conclusion
    };
    assert_eq!(conclusion.as_deref(), Some(expected),
        "rescue contract (states and branches): case {tag} must conclude {expected} within 120 s; events={:?}", rig.events("worker"));
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(rig.rescue("worker", &id).as_deref(), Some(expected), "rescue contract: exactly one conclusion per record");
    let enters = rig.enters("worker");
    assert_eq!(enters.len(), if expected == "submitted" { 2 } else { 1 },
        "rescue contract (states and branches): {expected}; enters={enters:?}");
    assert_eq!(rig.count("worker", "paste"), 1, "rescue contract (boundary rules): never re-typed");
    assert_notices(&rig, "worker", &id, expected, false);
    assert_detail(&rig, "worker", &id, expected, &[STUCK]);
}

/// Rescue contract (steps 2 and 5, Issue #590): the input lock held by a concurrent send for the whole window is the
/// silent `unconfirmed(deadline)`: one conclusion within 120 s, no key, no leader notice.
#[test]
fn rescue_input_lock_held_through_the_whole_window_reads_silent_unconfirmed_deadline() {
    input_lock_held("lock-window", None, "unconfirmed(deadline)");
}

/// Preservation guard for step 2 (green before and after the fix): the input lock held for a while at the check
/// is waited for within the window, and the stuck message still gets its one later Enter.
#[test]
fn rescue_guard_input_lock_held_briefly_at_the_check_is_waited_for_and_the_message_still_submitted() {
    input_lock_held("lock-brief", Some(Duration::from_secs(100)), "submitted");
}

#[test]
fn rescue_changed_carrier_reads_silent_unconfirmed_carrier_changed_and_never_keys_the_new_process() {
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
    let command = rig.composer_command("respawned", "pi", 0, Some(&text), &worker.launch_session);
    let cwd = rig.root.display().to_string();
    assert!(rig.tmux(&["respawn-pane", "-k", "-c", &cwd, "-t", &worker.pane, &command]).status.success(), "fixture: respawn-pane");
    rig.wait_ready("respawned");
    assert_ne!(rig.pane_pid(&worker.pane), worker.pid, "fixture: the carrier pid changed");
    let id = message_id(&receipt);
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    assert_eq!(conclusion.as_deref(), Some("unconfirmed(carrier_changed)"),
        "rescue contract (states and branches, Issue #590): a changed carrier process (pid + birth) concludes the silent \
         unconfirmed(carrier_changed)");
    std::thread::sleep(Duration::from_secs(5));
    assert!(rig.enters("respawned").is_empty() && rig.count("respawned", "paste") == 0,
        "rescue contract (states and branches): unconfirmed(carrier_changed) sends no key to the new process; events={:?}",
        rig.events("respawned"));
    assert_notices(&rig, "worker", &id, "unconfirmed(carrier_changed)", false);
    assert_detail(&rig, "worker", &id, "unconfirmed(carrier_changed)", &[STUCK]);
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
    let wrapper = rig.tmux_wrapper();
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
    std::thread::sleep(Duration::from_secs(3));
    assert_notices(&rig, "worker", &id, "failed(interrupted)", false);
}

/// A failed mode cancellation is not evidence that a rescue Enter failed.
#[test]
fn rescue_pi_copy_mode_cancellation_failure_is_silent_and_sends_no_key() {
    let mut rig = Rig::new("mode");
    let worker = rig.spawn("worker", "pi", 1, None);
    let leader = rig.spawn("leader", "raw", 0, None);
    rig.write_state(&[(&worker, "pi")], Rig::leader_record(&leader, None, None));
    let wrapper = rig.tmux_wrapper();
    let (receipt, elapsed) = rig.send_with("worker", STUCK, &[], Some(&wrapper), &[("HF1_REFUSE_PANE", worker.pane.clone())]);
    let sent_at = Instant::now();
    assert_scheduled(&receipt, "a pi worker");
    assert_send_did_not_wait(elapsed);
    rig.delivered("worker", "swallowed");
    // Someone scrolls the recipient's pane: tmux copy mode, which this tmux then refuses to cancel.
    assert!(rig.tmux(&["copy-mode", "-t", &worker.pane]).status.success(), "fixture: copy-mode");
    let mode = rig.tmux(&["display-message", "-p", "-t", &worker.pane, "#{pane_in_mode}"]);
    assert_eq!(String::from_utf8_lossy(&mode.stdout).trim(), "1", "fixture: the pane is in copy mode");
    let id = message_id(&receipt);
    let conclusion = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
    let refused = std::fs::read_to_string(wrapper.join("refused.log")).unwrap_or_default();
    assert_eq!(conclusion.as_deref(), Some("failed(mode_cancel)"),
        "rescue contract (states and branches): the paste is seen unsubmitted and copy mode could not be cancelled, so the \
         record concludes failed(mode_cancel); refused copy-mode commands: {refused:?}; screen=\n{}", rig.screen(&worker.pane));
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(rig.enters("worker").len(), 1, "failed(mode_cancel) sends no key: {:?}", rig.enters("worker"));
    assert_eq!(rig.count("worker", "paste"), 1, "never re-typed");
    assert_eq!(rig.count("worker", "escape") + rig.count("worker", "ctrl_c"), 0, "no Escape or Ctrl-C");
    assert_notices(&rig, "worker", &id, "failed(mode_cancel)", false);
    assert_detail(&rig, "worker", &id, "failed(mode_cancel)", &[STUCK]);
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
    // The text a native user turn carries for this message is exactly what the delivery pasted.
    assert_eq!(rig.pasted("pworker"), framed, "fixture: the delivery pastes the rendered message");
    assert_eq!(rig.pasted("cworker"), framed, "fixture: the delivery pastes the rendered message");
    // Folded paste capsules read as the runtime readers report them, idle (Pi) and busy (Claude).
    rig.control("pworker", "normal");
    rig.control("pworker", "draft:[paste #2 +12 lines]");
    rig.control("cworker", "draft:[Pasted text #2 +12 lines]");
    rig.control("cworker", "busy");
    std::thread::sleep(Duration::from_millis(300));
    let screen = rig.screen(&p.pane);
    assert_eq!(pi::interaction::complete_composer_status(&screen), Some((false, "[paste #2 +12 lines]".to_string())), "{screen}");
    let screen = rig.screen(&c.pane);
    assert_eq!(claude::interaction::inspect_legacy_composer(&screen),
        Some((InputSurface::Busy, "[Pasted text #2 +12 lines]".to_string())), "{screen}");
    // A status row as wide as the pane over the editor: the delivery readers' capture keeps each terminal row and
    // reads the waiting paste; joining wrapped rows (`capture-pane -J`) merges the status row with the top ruler.
    let mut fill = Rig::new("fixture-fill");
    let f = fill.spawn("worker", "pi-fill", 1, None);
    let l = fill.spawn("leader", "raw", 0, None);
    fill.write_state(&[(&f, "pi")], Rig::leader_record(&l, None, None));
    let (receipt, _) = fill.send("worker", STUCK, &[]);
    assert_physical(&receipt);
    fill.delivered("worker", "swallowed");
    std::thread::sleep(Duration::from_millis(300));
    let plain = fill.screen(&f.pane);
    assert_eq!(pi::interaction::complete_composer_status(&plain), Some((false, framed.clone())), "{plain}");
    let joined = String::from_utf8_lossy(&fill.tmux(&["capture-pane", "-p", "-J", "-t", &f.pane]).stdout).into_owned();
    assert_eq!(pi::interaction::complete_composer_status(&joined), None, "fixture: the joined capture loses the top ruler:\n{joined}");
    // A pane in tmux copy mode still captures its own screen, so a waiting paste stays readable.
    assert!(fill.tmux(&["copy-mode", "-t", &f.pane]).status.success(), "fixture: copy-mode");
    std::thread::sleep(Duration::from_millis(300));
    let plain = fill.screen(&f.pane);
    assert_eq!(pi::interaction::complete_composer_status(&plain), Some((false, framed.clone())), "copy mode:\n{plain}");
    let (stopped, _) = fill.cli(&["stop"], None, &[]);
    assert!(stopped.status.success(), "fixture: team stop: {}", String::from_utf8_lossy(&stopped.stdout));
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

mod deadline {
    //! Inject faults only on the follow-up. Observe commands as well as their effects:
    //! a failed Enter attempt must never be authorized a second time.
    use super::*;

    fn exercise(fault: &str, provider: &str, expected: &str) {
        let mut rig = Rig::new(fault);
        let worker = rig.spawn("worker", provider, 1, None);
        let leader = rig.spawn("leader", "raw", 0, None);
        rig.write_state(
            &[(&worker, provider)],
            Rig::leader_record(&leader, None, None),
        );
        let wrapper = rig.tmux_wrapper();
        let (receipt, elapsed) = rig.send_with("worker", STUCK, &[], Some(&wrapper), &[]);
        let sent_at = Instant::now();
        assert_scheduled(&receipt, provider);
        assert_send_did_not_wait(elapsed);
        rig.delivered("worker", "swallowed");
        std::fs::write(wrapper.join("fault"), format!("{fault} {}", worker.pane)).unwrap();

        let id = message_id(&receipt);
        let verdict = rig.conclusion("worker", &id, sent_at, CONCLUSION_BUDGET);
        let events = std::fs::read_to_string(wrapper.join("fault.events")).unwrap();
        let count = |event: &str| events.lines().filter(|line| *line == event).count();
        assert!(
            count("probe") > 0,
            "fixture did not exercise the mode probe"
        );
        assert_eq!(count("cancel"), 0, "pane was not in copy mode");
        assert_eq!(verdict.as_deref(), Some(expected), "{fault}: {events}");
        assert_eq!(rig.count("worker", "paste"), 1);
        assert_notices(&rig, "worker", &id, expected, false);
        assert_detail(
            &rig,
            "worker",
            &id,
            expected,
            &[STUCK, "private-invalid-mode", "private-probe-diagnostic"],
        );
        let enters = rig.enters("worker");
        if expected == "submitted" {
            if fault == "transient" {
                assert!(count("probe") >= 2, "no fresh mode observation");
            } else {
                assert_eq!(count("released"), 1, "key lost at the sample deadline");
            }
            assert_eq!(count("key"), 1, "only one press intent is allowed");
            assert_eq!(enters.len(), 2);
            assert_eq!(enters[1]["action"], "submitted");
            assert_eq!(enters[1]["input"], enters[0]["input"]);
            let after = enters[1]["t"].as_f64().unwrap() - enters[0]["t"].as_f64().unwrap();
            assert!((89.0..=120.0).contains(&after), "later Enter at {after}s");
        } else {
            assert_eq!(count("key"), 0);
            assert_eq!(enters.len(), 1);
            let record = rig
                .inbox("worker")
                .into_iter()
                .find(|m| contains_string(m, &id))
                .unwrap();
            let detail = find_field(&record, "rescue_detail").unwrap();
            assert!(!detail.contains("cancel"), "{detail}");
            match fault {
                "timeout" => assert!(detail.contains("timeout"), "{detail}"),
                "invalid" => assert!(detail.contains("invalid"), "{detail}"),
                _ => assert!(
                    detail.contains("mode") && !detail.contains("invalid"),
                    "{detail}"
                ),
            }
        }
    }

    #[test]
    fn pi_authorized_enter_outlives_observation_slice() {
        exercise("slow-key", "pi", "submitted");
    }

    #[test]
    fn pi_transient_mode_observation_is_rechecked_before_intent() {
        exercise("transient", "pi", "submitted");
    }

    #[test]
    fn invalid_mode_is_not_a_refused_cancel() {
        exercise("invalid", "claude", "unconfirmed(surface_unreadable)");
    }

    #[test]
    fn failed_mode_read_is_not_a_refused_cancel() {
        exercise("unavailable", "claude", "unconfirmed(surface_unreadable)");
    }

    #[test]
    fn timed_out_mode_read_is_not_a_refused_cancel() {
        exercise("timeout", "claude", "unconfirmed(surface_unreadable)");
    }
}
