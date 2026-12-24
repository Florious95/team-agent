//! M56: a Claude seat forked from another seat keeps its own session across a team stop and
//! `restart --session preserve`. Each case drives the real binary on a private tmux server with an
//! isolated HOME. Claude is scripted, so no model or credential is involved.
//!
//! What the script reproduces was read from Claude Code 2.1.354 transcripts of a real fork: the
//! child's file is created by its first turn, starts with the parent's records with `sessionId`
//! rewritten to the child's, and keeps the parent's stored system prompt, so it names the parent and
//! never the child.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TEAM: &str = "m56";
const PARENT_MARKER: &str = "You are Team Agent worker `arch`";
/// The transcript head Team Agent reads for a seat's name; a record cut by its end is not read.
const HEAD: usize = 64 * 1024;

/// Where a fresh transcript stores the system prompt that names its seat.
#[derive(Clone, Copy)]
enum Prompt {
    /// The name starts at this byte.
    NameAt(usize),
    /// The record holding the name ends before this byte.
    EndsAt(usize),
}
/// The offsets in the real probe's fork, and in Aaron's real align session.
const TYPICAL: Prompt = Prompt::NameAt(58_107);
const ALIGN: Prompt = Prompt::NameAt(62_278);

impl Prompt {
    #[track_caller]
    fn assert_in(self, transcript: &str) {
        let name = transcript.find(PARENT_MARKER).expect("fixture: the transcript names arch");
        let end = name + transcript[name..].find('\n').unwrap() + 1;
        match self {
            Self::NameAt(at) => assert_eq!(name, at, "fixture: the name's offset"),
            Self::EndsAt(at) => assert_eq!(end, at, "fixture: the end of the record with the name"),
        }
    }
}

const CLAUDE: &str = r##"
import datetime, json, os, re, signal, sys, tty, uuid
from pathlib import Path

args, root = sys.argv[1:], Path(__file__).resolve().parent
if "--version" in args:
    print("2.1.354 (Claude Code)")
    sys.exit(0)
if not sys.stdin.isatty():
    sys.exit(0)
signal.alarm(170)  # Bounded lifetime even if the owning test never cleans up.

def value(flag):
    return args[args.index(flag) + 1] if flag in args else None

NAME = "You are Team Agent worker `%s`"
prompt = value("--append-system-prompt")
seat = re.search(NAME % "([^`]+)", prompt).group(1)
resumed, forked = value("--resume"), "--fork-session" in args
session = value("--session-id") if forked or not resumed else resumed
settings = json.loads((root / "settings.json").read_text())
owner = settings["owners"].get(seat, seat)
prompt = prompt.replace(NAME % seat, NAME % owner)
projects = Path(os.environ["HOME"], ".claude/projects", re.sub(r"[^a-zA-Z0-9]", "-", os.getcwd()))
projects.mkdir(parents=True, exist_ok=True)

def path(sid):
    return projects / (sid + ".jsonl")

def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"

def dump(records):
    return "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in records)

def record(**fields):
    return {"parentUuid": None, "isSidechain": False, **fields, "uuid": str(uuid.uuid4()), "timestamp": now(),
            "userType": "external", "entrypoint": "cli", "cwd": os.getcwd(), "sessionId": session, "version": "2.1.354"}

def turn(text):
    return [record(type="user", message={"role": "user", "content": text}, promptSource="typed"),
            record(type="assistant", message={"role": "assistant", "type": "message", "model": "claude-haiku-5-5",
                   "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"})]

def header():
    title = (seat + "-whimsical-garden-lantern")[:24]
    return [{"type": "custom-title", "customTitle": title, "sessionId": session},
            {"type": "agent-name", "agentName": title, "sessionId": session},
            {"type": "permission-mode", "permissionMode": "bypassPermissions", "sessionId": session}]

def fresh(text):
    user, answer = turn(text)
    skills = record(type="attachment", attachment={"type": "skill_listing", "content": ""})
    system = record(type="attachment", session_id=session, attachment={"type": "prompt_snapshot",
        "systemPrompt": ["You are an agent.", "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__", prompt]})
    records = header() + [user, skills, system, answer]
    data = dump(records).encode()
    at = data.find((NAME % owner).encode())
    if not settings["name"]:
        at = data.find(b"\n", at) + 1
    skills["attachment"]["content"] = "s" * (settings["at"] - at)
    return records

def inherited():
    # Only sessionId moves to the child; a stored session_id keeps the parent's.
    old = [json.loads(line) for line in path(resumed).read_text().splitlines()]
    return header() + [{**r, "sessionId": session} for r in old[len(header()):]]

def submit(text):
    if path(session).exists():
        added = turn(text)
    elif forked:
        added = inherited() + turn(text)
    else:
        added = fresh(text)
    with path(session).open("a", encoding="utf-8") as out:
        out.write(dump(added))

rule = "─" * 80
tty.setraw(0)
os.write(1, ("\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[H" + f"Claude Code v2.1.354\r\n\r\n{rule}\r\n❯ \r\n{rule}").encode())
with (root / "launches").open("a") as out:
    out.write(json.dumps({"seat": seat, "session": session, "resumed": resumed, "forked": forked}) + "\n")

PASTE = re.compile(rb"\x1b\[200~(.*?)\x1b\[201~", re.S)
pending = b""
while chunk := os.read(0, 65536):
    pending += chunk
    typed = PASTE.sub(b"", pending)
    if b"\x1b[200~" not in typed and b"\r" in typed:  # Enter outside a paste submits.
        text = b"".join(PASTE.findall(pending)) or pending
        submit(text.decode(errors="replace").replace("\r", "\n").strip("\n"))
        pending = b""
"##;

struct Lab {
    ws: TestWorkspace,
    path: String,
}

impl Lab {
    /// A started team of Claude seats. `owners` makes a seat's transcript name another seat.
    fn start(tag: &str, seats: &[&str], prompt: Prompt, owners: Value) -> Self {
        let (name, at) = match prompt {
            Prompt::NameAt(at) => (true, at),
            Prompt::EndsAt(at) => (false, at),
        };
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let lab = Self { path: std::env::var("PATH").unwrap(), ws };
        let (bin, spec) = (lab.dir("bin"), lab.dir("spec"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(spec.join("agents")).unwrap();
        fs::write(bin.join("shim.py"), CLAUDE).unwrap();
        fs::write(bin.join("settings.json"), serde_json::json!({"name": name, "at": at, "owners": owners}).to_string()).unwrap();
        // macOS python3 re-executes itself and loses argv[0], which names the seat's provider.
        let claude = format!("#!/bin/bash\nexec -a claude /bin/bash -c 'python3 -I \"$@\"; exit $?' claude '{}' \"$@\"\n", bin.join("shim.py").display());
        fs::write(bin.join("claude"), claude).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(spec.join("TEAM.md"), format!("---\nname: {TEAM}\nobjective: \"Probe.\"\ndisplay_backend: none\nprovider: claude\ndangerously_skip_permissions: true\nauth_mode: subscription\n---\n\nReport results.\n")).unwrap();
        for seat in seats {
            fs::write(spec.join(format!("agents/{seat}.md")), format!("---\nname: {seat}\nrole: \"Execute the assigned tasks for role {seat}.\"\nprovider: claude\nmodel: claude-haiku-5-5\ndangerously_skip_permissions: true\ntools:\n  - mcp_team\n---\n\n# Role: {seat}\n")).unwrap();
        }
        let lab = Self { path: format!("{}:{}", bin.display(), lab.path), ..lab };
        lab.ok(&["start", "--from", spec.to_str().unwrap(), "--workspace", lab.root(), "--team", TEAM, "--json"]);
        for seat in seats {
            lab.launched(seat, 1);
        }
        lab
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.ws.caller.as_ref().unwrap().root().join(format!("m56-{name}"))
    }

    fn root(&self) -> &str {
        self.ws.path().to_str().unwrap()
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let out = run_ta_env(&self.ws, args, &[("PATH", &self.path)]);
        if self.ws.state_json_path().exists() {
            if let Some(socket) = self.ws.read_state()["tmux_socket"].as_str().map(Path::new).filter(|path| path.exists()) {
                self.ws.register_owned_tmux_socket(socket);
            }
        }
        out
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.exit_code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        let receipt = out.json();
        assert_ne!(receipt["ok"], false, "{args:?}: {receipt}");
        receipt
    }

    fn launches(&self, seat: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.dir("bin").join("launches")).unwrap_or_default();
        text.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).filter(|launch| launch["seat"] == seat).collect()
    }

    /// The seat's `count`th and latest launch.
    #[track_caller]
    fn launched(&self, seat: &str, count: usize) -> Value {
        wait_for_or_panic(&format!("launch {count} of {seat}"), || self.launches(seat).len() >= count, Duration::from_secs(15));
        let mut launches = self.launches(seat);
        assert_eq!(launches.len(), count, "{seat}: {launches:?}");
        launches.pop().unwrap()
    }

    fn transcript(&self, session: &str) -> String {
        let folder: String = self.root().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let path = self.ws.caller.as_ref().unwrap().home().join(".claude/projects").join(folder).join(format!("{session}.jsonl"));
        fs::read_to_string(path).unwrap_or_default()
    }

    /// Delivers a task to the seat and waits until its session has recorded the turn.
    #[track_caller]
    fn task(&self, seat: &str, session: &str, text: &str) {
        let sent = self.ok(&["send", seat, text, "--task", text, "--report-status", "done", "--workspace", self.root(), "--team", TEAM, "--json"]);
        assert_eq!(sent["status"], "sent", "{sent}");
        wait_for_or_panic(&format!("{seat} to record {text}"), || self.transcript(session).contains(text), Duration::from_secs(10));
    }

    fn stop(&self) {
        self.ok(&["stop", "--workspace", self.root(), "--team", TEAM, "--json"]);
    }

    fn reopen(&self) -> TaResult {
        self.run(&["restart", self.root(), "--team", TEAM, "--session", "preserve", "--json"])
    }

    fn row(&self, seat: &str) -> Value {
        self.ws.read_state()["teams"][TEAM]["agents"][seat].clone()
    }

    /// The reopened seat runs on the same session, and its next task goes there.
    #[track_caller]
    fn assert_kept(&self, seat: &str, session: &str, launch: usize) {
        let resumed = self.launched(seat, launch);
        assert_eq!((resumed["resumed"].as_str(), &resumed["forked"]), (Some(session), &Value::Bool(false)), "{seat} was not resumed on its own session: {resumed}");
        let row = self.row(seat);
        assert_eq!((row["session_id"].as_str(), row["status"].as_str()), (Some(session), Some("running")), "{row}");
        self.task(seat, session, &format!("{seat}-after-reopen"));
    }
}

/// Fork `arch` as `tests` after `arch` worked, give `tests` a task, stop the team, and reopen it.
#[track_caller]
fn assert_fork_survives_reopen(tag: &str, prompt: Prompt) {
    let lab = Lab::start(tag, &["arch"], prompt, serde_json::json!({}));
    let parent = lab.launched("arch", 1)["session"].as_str().unwrap().to_owned();
    lab.task("arch", &parent, "parent-task");

    lab.ok(&["agent", "fork", "arch", "--as", "tests", "--workspace", lab.root(), "--team", TEAM, "--json"]);
    let forked = lab.launched("tests", 1);
    assert_eq!((forked["resumed"].as_str(), &forked["forked"]), (Some(parent.as_str()), &Value::Bool(true)), "{forked}");
    let child = forked["session"].as_str().unwrap().to_owned();
    assert_ne!(child, parent);
    lab.task("tests", &child, "child-task");

    let copy = lab.transcript(&child);
    prompt.assert_in(&copy);
    assert!(!copy.contains("worker `tests`") && copy.contains("parent-task"), "fixture: an inherited transcript");
    assert!(copy.lines().all(|line| serde_json::from_str::<Value>(line).unwrap()["sessionId"] == child.as_str()), "fixture: every record is the child's");

    lab.stop();
    let out = lab.reopen();
    assert_eq!(out.exit_code, 0, "restart --session preserve: {}{}; tests: {}", out.stdout, out.stderr, lab.row("tests"));
    assert_eq!(out.json()["ok"], true, "{}", out.stdout);
    lab.assert_kept("tests", &child, 2);
    lab.assert_kept("arch", &parent, 2);
    assert!(!lab.transcript(&parent).contains("child-task"), "the child wrote into the parent's session");
}

#[test]
fn a_forked_claude_seat_survives_stop_and_reopen() {
    assert_fork_survives_reopen("m56-typical", TYPICAL);
}

#[test]
fn a_fork_that_names_its_parent_near_the_end_of_the_head_survives() {
    assert_fork_survives_reopen("m56-align", ALIGN);
}

#[test]
fn a_fork_that_names_its_parent_in_the_last_record_of_the_head_survives() {
    assert_fork_survives_reopen("m56-border", Prompt::EndsAt(HEAD));
}

/// The same journey, except that the record with the parent's name ends one byte past the head.
#[test]
fn control_a_fork_that_names_its_parent_past_the_head_survives() {
    assert_fork_survives_reopen("m56-past", Prompt::EndsAt(HEAD + 1));
}

#[test]
fn control_an_unforked_claude_seat_survives_stop_and_reopen() {
    let lab = Lab::start("m56-plain", &["arch"], TYPICAL, serde_json::json!({}));
    let session = lab.launched("arch", 1)["session"].as_str().unwrap().to_owned();
    lab.task("arch", &session, "parent-task");
    lab.stop();
    let out = lab.reopen();
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    lab.assert_kept("arch", &session, 2);
}

/// Only a fork may inherit another seat's name: here `tests` was started on its own, and the
/// transcript at its session id belongs to `arch`.
#[test]
fn control_an_unforked_seat_is_still_refused_another_seats_transcript() {
    let lab = Lab::start("m56-foreign", &["arch", "tests"], TYPICAL, serde_json::json!({"tests": "arch"}));
    let session = lab.launched("tests", 1)["session"].as_str().unwrap().to_owned();
    lab.task("tests", &session, "own-task");
    TYPICAL.assert_in(&lab.transcript(&session));
    lab.stop();
    let out = lab.reopen();
    let error = out.json()["error"].as_str().unwrap_or_default().to_owned();
    assert_eq!(out.exit_code, 1, "a foreign transcript was accepted: {}{}", out.stdout, out.stderr);
    assert!(error.starts_with("resume_not_ready before stop: tests has no captured session"), "{error}");
    assert!(lab.row("tests")["session_id"].is_null(), "{}", lab.row("tests"));
    assert_eq!(lab.launches("tests").len(), 1, "a refused reopen started the seat");
}
