//! M56: a seat forked from a Claude seat owns the child session assigned at its fork.
//!
//! Claude copies the parent's records into the child's transcript, so that transcript names the parent
//! (or an earlier ancestor). The seat row's `forked_session_id` is the only thing that excuses the name,
//! and only for that session. Capture is checked through the public library; the rest drives the real
//! binary on a private tmux server with a scripted Claude, so no model or credential is involved.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use team_agent::provider::get_adapter;
use team_agent::provider::session::capture::{capture_missing_provider_sessions_once, CapturePassReport};

const TEAM: &str = "m56";
const CHILD: &str = "7a908947-1111-4222-8333-444444444444";
const OTHER: &str = "0b1c2d3e-1111-4222-8333-444444444444";

fn slug(cwd: &Path) -> String {
    cwd.to_str().unwrap().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

// ---- Capture, through the public library ----

/// One capture pass for a running seat `tests` whose assigned session is `CHILD`. The transcript at that
/// id names `owner`, says it is `session`, carries the CLI title `title`, and keeps a parent's `session_id`.
fn capture(forked: Option<&str>, owner: &str, session: &str, title: &str, peer: Value) -> (Value, CapturePassReport) {
    let ws = TestWorkspace::new("m56-capture");
    let folder = ws.path().join("projects").join(slug(ws.path()));
    fs::create_dir_all(&folder).unwrap();
    let transcript = folder.join(format!("{CHILD}.jsonl"));
    let records = [
        json!({"type": "agent-name", "agentName": title, "sessionId": session}),
        json!({"type": "user", "cwd": ws.path(), "sessionId": session, "message": {"role": "user", "content": "parent task"}}),
        json!({"type": "attachment", "cwd": ws.path(), "sessionId": session, "session_id": OTHER,
            "attachment": {"systemPrompt": [format!("You are Team Agent worker `{owner}`")]}}),
    ];
    fs::write(&transcript, records.map(|r| format!("{r}\n")).concat()).unwrap();
    let mut row = json!({"provider": "claude", "status": "running", "spawn_cwd": ws.path(),
        "claude_projects_root": ws.path().join("projects"), "_pending_session_id": CHILD,
        "first_send_at": "2026-12-24T00:00:00Z"});
    if let Some(forked) = forked {
        row["forked_session_id"] = json!(forked);
    }
    let mut state = json!({"agents": {"tests": row}});
    if peer.is_object() {
        state["agents"]["peer"] = peer;
        state["agents"]["peer"]["rollout_path"] = json!(transcript);
    }
    let report = capture_missing_provider_sessions_once(&mut state, &mut get_adapter, true, 0).unwrap();
    let row = state["agents"]["tests"].clone();
    if row["session_id"] == CHILD {
        assert_eq!(row["rollout_path"], json!(transcript), "{row}");
    }
    (row, report)
}

#[track_caller]
fn assert_captured((row, report): (Value, CapturePassReport)) {
    assert_eq!(row["session_id"], CHILD, "the fork's own session was not captured: {row} {report:?}");
    assert_eq!(row["capture_state"], "captured", "{row}");
    assert!(row["_pending_session_id"].is_null() && row["captured_at"].is_string() && row["captured_via"].is_string(), "{row}");
    assert_eq!(row["forked_session_id"], CHILD, "capture dropped the fork mark: {row}");
    assert_eq!((report.assigned, report.identity_mismatches), (vec!["tests".to_string()], vec![]));
}

#[track_caller]
fn assert_not_captured((row, report): &(Value, CapturePassReport)) {
    assert!(row["session_id"].is_null() && row["rollout_path"].is_null(), "captured: {row}");
    assert_eq!(row["_pending_session_id"], CHILD, "the assigned id was lost: {row}");
    assert!(report.assigned.is_empty(), "{report:?}");
}

#[test]
fn capture_accepts_a_forks_assigned_session_that_names_its_parent() {
    assert_captured(capture(Some(CHILD), "arch", CHILD, "tests", Value::Null));
}

/// The name comes from the first ancestor. No seat with that name exists, and none is needed.
#[test]
fn capture_accepts_a_fork_of_a_fork_that_names_an_earlier_ancestor() {
    assert_captured(capture(Some(CHILD), "removed-grandparent", CHILD, "tests", Value::Null));
}

#[test]
fn control_capture_refuses_another_seats_name_without_a_matching_fork_mark() {
    for forked in [None, Some(""), Some(OTHER)] {
        let refused = capture(forked, "arch", CHILD, "tests", Value::Null);
        assert_not_captured(&refused);
        let mismatches = &refused.1.identity_mismatches;
        assert_eq!(mismatches.len(), 1, "{forked:?}: {mismatches:?}");
        assert_eq!((mismatches[0].agent_id.as_str(), mismatches[0].embedded_agent_id.as_str()), ("tests", "arch"));
    }
}

/// The fork mark excuses the name only: every other ownership check still applies.
#[test]
fn control_capture_keeps_the_other_checks_for_a_fork() {
    assert_not_captured(&capture(Some(CHILD), "arch", OTHER, "tests", Value::Null));
    assert_not_captured(&capture(Some(CHILD), "arch", CHILD, "Claude Leader", Value::Null));
    let holder = json!({"provider": "claude", "status": "running", "session_id": CHILD,
        "captured_at": "2026-12-24T00:00:00Z", "captured_via": "fs_watch", "capture_state": "captured"});
    assert_not_captured(&capture(Some(CHILD), "arch", CHILD, "tests", holder));
}

// ---- The real binary ----

/// Creates a session's file on its first turn. A fork's file starts with the parent's records, with only
/// `sessionId` rewritten. `owners` makes a seat's fresh transcript name another seat.
const CLAUDE: &str = r##"
import json, os, re, signal, sys, tty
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
seat = re.search(NAME % "([^`]+)", value("--append-system-prompt")).group(1)
resumed, forked = value("--resume"), "--fork-session" in args
session = value("--session-id") if forked or not resumed else resumed
owner = json.loads((root / "owners.json").read_text()).get(seat, seat)
projects = Path(os.environ["HOME"], ".claude/projects", re.sub(r"[^a-zA-Z0-9]", "-", os.getcwd()))
projects.mkdir(parents=True, exist_ok=True)

def path(sid):
    return projects / (sid + ".jsonl")

def record(**fields):
    return {**fields, "cwd": os.getcwd(), "sessionId": session, "version": "2.1.354"}

def submit(text):
    records = []
    if not path(session).exists():
        if forked:
            records = [{**json.loads(line), "sessionId": session} for line in path(resumed).read_text().splitlines()]
        else:
            records = [record(type="attachment", session_id=session, attachment={"systemPrompt": [NAME % owner]})]
    records += [record(type="user", message={"role": "user", "content": text}),
                record(type="assistant", message={"role": "assistant", "content": [{"type": "text", "text": "ok"}]})]
    with path(session).open("a", encoding="utf-8") as out:
        out.write("".join(json.dumps(r) + "\n" for r in records))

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
        submit((b"".join(PASTE.findall(pending)) or pending).decode(errors="replace").strip())
        pending = b""
"##;

struct Lab {
    ws: TestWorkspace,
    path: String,
}

impl Lab {
    fn start(tag: &str) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let mut lab = Self { ws, path: String::new() };
        let (bin, spec) = (lab.dir("bin"), lab.dir("spec"));
        lab.path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(spec.join("agents")).unwrap();
        fs::write(bin.join("shim.py"), CLAUDE).unwrap();
        fs::write(bin.join("owners.json"), "{}").unwrap();
        // macOS python3 re-executes itself and loses argv[0], which names the seat's provider.
        let claude = format!("#!/bin/bash\nexec -a claude /bin/bash -c 'python3 -I \"$@\"; exit $?' claude '{}' \"$@\"\n", bin.join("shim.py").display());
        fs::write(bin.join("claude"), claude).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(spec.join("TEAM.md"), format!("---\nname: {TEAM}\nobjective: \"Probe.\"\ndisplay_backend: none\nprovider: claude\ndangerously_skip_permissions: true\nauth_mode: subscription\n---\n\nReport results.\n")).unwrap();
        fs::write(spec.join("agents/arch.md"), "---\nname: arch\nrole: \"Do the assigned tasks.\"\nprovider: claude\nmodel: claude-haiku-5-5\ndangerously_skip_permissions: true\ntools:\n  - mcp_team\n---\n\n# Role\n").unwrap();
        lab.ok(&["start", "--from", spec.to_str().unwrap()]);
        let session = lab.launched("arch", 1);
        lab.task("arch", &session, "parent-task");
        lab
    }

    /// A team whose `arch` worked, was forked as `tests`, and whose `tests` worked. Returns the child id.
    fn forked(tag: &str) -> (Self, String) {
        let lab = Self::start(tag);
        let child = lab.fork("arch", "tests");
        (lab, child)
    }

    #[track_caller]
    fn fork(&self, source: &str, target: &str) -> String {
        self.ok(&["agent", "fork", source, "--as", target]);
        let child = self.launched(target, 1);
        assert_eq!(self.launches(target)[0]["forked"], true);
        self.task(target, &child, &format!("{target}-task"));
        let copy = fs::read_to_string(self.transcript(&child)).unwrap();
        assert!(copy.contains("worker `arch`") && copy.contains("parent-task"), "fixture: an inherited transcript");
        child
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.ws.caller.as_ref().unwrap().root().join(format!("m56-{name}"))
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let mut args = args.to_vec();
        if args != ["restart", self.root()] {
            args.extend(["--workspace", self.root()]);
        }
        args.extend(["--team", TEAM, "--json"]);
        let out = run_ta_env(&self.ws, &args, &[("PATH", &self.path)]);
        if self.ws.state_json_path().exists() {
            if let Some(socket) = self.ws.read_state()["tmux_socket"].as_str().map(Path::new).filter(|path| path.exists()) {
                self.ws.register_owned_tmux_socket(socket);
            }
        }
        out
    }

    fn root(&self) -> &str {
        self.ws.path().to_str().unwrap()
    }

    /// The path form of restart rebuilds the whole team at once and preserves sessions by default.
    fn rebuild(&self) -> TaResult {
        self.run(&["restart", self.root()])
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.exit_code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        out.json()
    }

    fn launches(&self, seat: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.dir("bin").join("launches")).unwrap_or_default();
        text.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).filter(|launch| launch["seat"] == seat).collect()
    }

    /// The session of the seat's `count`th and latest launch.
    #[track_caller]
    fn launched(&self, seat: &str, count: usize) -> String {
        wait_for_or_panic(&format!("launch {count} of {seat}"), || self.launches(seat).len() >= count, Duration::from_secs(15));
        let launches = self.launches(seat);
        assert_eq!(launches.len(), count, "{seat}: {launches:?}");
        launches[count - 1]["session"].as_str().unwrap().to_owned()
    }

    fn transcript(&self, session: &str) -> PathBuf {
        let home = self.ws.caller.as_ref().unwrap().home();
        home.join(".claude/projects").join(slug(self.ws.path())).join(format!("{session}.jsonl"))
    }

    /// Delivers a task to the seat and waits until its session has recorded the turn.
    #[track_caller]
    fn task(&self, seat: &str, session: &str, text: &str) {
        self.ok(&["send", seat, text, "--task", text, "--report-status", "done"]);
        let recorded = || fs::read_to_string(self.transcript(session)).unwrap_or_default().contains(text);
        wait_for_or_panic(&format!("{seat} to record {text}"), recorded, Duration::from_secs(10));
    }

    fn row(&self, seat: &str) -> Value {
        self.ws.read_state()["teams"][TEAM]["agents"][seat].clone()
    }

    fn set(&self, seat: &str, fields: Value) {
        self.ws.mutate_agent_everywhere(seat, |row| {
            for (key, value) in fields.as_object().unwrap() {
                match value {
                    Value::Null => row.remove(key),
                    value => row.insert(key.clone(), value.clone()),
                };
            }
        });
    }

    /// Puts the seat's row in the form the release before M56 leaves it: assigned, never captured.
    fn before_upgrade(&self, seat: &str, child: &str) {
        self.set(seat, json!({"_pending_session_id": child, "forked_session_id": null, "session_id": null, "rollout_path": null,
            "captured_at": null, "captured_via": null, "attribution_confidence": null, "capture_state": null}));
    }

    /// Records `rollout` as the seat's captured session, so only the later identity check is under test.
    fn bind(&self, seat: &str, child: &str, rollout: &Path, forked: Option<&str>) {
        self.set(seat, json!({"_pending_session_id": null, "forked_session_id": forked, "session_id": child, "rollout_path": rollout,
            "captured_at": "2026-12-24T00:00:00Z", "captured_via": "fs_watch", "attribution_confidence": "high", "capture_state": "captured"}));
    }

    fn events(&self, name: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.ws.events_jsonl_path()).unwrap_or_default();
        text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter(|event| event["event"] == name).collect()
    }

    fn reopen(&self) -> TaResult {
        self.run(&["restart", "--session", "preserve"])
    }

    #[track_caller]
    fn assert_reopens(&self, seat: &str, session: &str, launch: usize) {
        assert_eq!(self.launched(seat, launch), session, "{seat} did not come back on its own session");
        let last = self.launches(seat).pop().unwrap();
        assert_eq!((&last["resumed"], &last["forked"]), (&json!(session), &json!(false)), "{last}");
        assert_eq!(self.row(seat)["session_id"], session, "{}", self.row(seat));
    }

    #[track_caller]
    fn assert_refused(&self, out: &TaResult, seat: &str, launches: usize, reason: &str) {
        let text = format!("{}{}", out.stdout, out.stderr);
        assert_eq!(out.exit_code, 1, "a session that is not proven to be {seat}'s was accepted: {text}");
        assert!(text.contains(reason), "refused for another reason: {text}");
        assert_eq!(self.launches(seat).len(), launches, "a refusal started {seat}");
    }
}

#[test]
fn a_claude_fork_marks_its_row_with_the_assigned_child_session() {
    let (lab, child) = Lab::forked("m56-mark");
    let (parent, fork) = (lab.row("arch"), lab.row("tests"));
    assert!(parent["forked_session_id"].is_null() && fork["forked_from"].is_null(), "{parent} {fork}");
    assert_eq!(fork["forked_session_id"], child, "the fork left no mark on its row: {fork}");
}

#[test]
fn a_fork_can_be_forked_and_all_three_seats_reopen_on_their_own_sessions() {
    let (lab, child) = Lab::forked("m56-chain");
    let grandchild = lab.fork("tests", "qa");
    lab.ok(&["stop"]);
    let out = lab.reopen();
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    for (seat, session) in [("tests", &child), ("qa", &grandchild)] {
        lab.assert_reopens(seat, session, 2);
        assert_eq!(lab.row(seat)["forked_session_id"], session.as_str(), "{}", lab.row(seat));
    }
}

#[test]
fn a_team_restart_and_its_later_check_accept_a_captured_fork() {
    let (lab, child) = Lab::forked("m56-restart");
    lab.bind("tests", &child, &lab.transcript(&child), Some(&child));
    let out = lab.rebuild();
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    lab.assert_reopens("tests", &child, 2);
    let checks = lab.events("restart.resume_postflight");
    let check = checks.iter().find(|event| event["agent_id"] == "tests").expect("no check after the restart");
    assert_eq!((&check["identity_ok"], &check["embedded_agent_id"]), (&json!(true), &json!("arch")), "{check}");
}

#[test]
fn a_single_seat_start_accepts_a_captured_fork() {
    let (lab, child) = Lab::forked("m56-start");
    lab.ok(&["stop", "tests"]);
    lab.bind("tests", &child, &lab.transcript(&child), Some(&child));
    let out = lab.run(&["start", "tests", "--session", "preserve"]);
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    lab.assert_reopens("tests", &child, 2);
}

/// Without the mark, with another session's mark, or with a file that is not the session's own, the name decides.
#[test]
fn control_a_captured_session_naming_another_seat_is_refused_without_a_matching_mark() {
    let (lab, child) = Lab::forked("m56-foreign");
    let (own, moved) = (lab.transcript(&child), lab.dir("moved.jsonl"));
    fs::copy(&own, &moved).unwrap();
    for (rollout, forked) in [(&own, None), (&own, Some(OTHER)), (&moved, Some(child.as_str()))] {
        lab.bind("tests", &child, rollout, forked);
        lab.assert_refused(&lab.rebuild(), "tests", 1, "session_identity_mismatch");
    }
    lab.ok(&["stop", "tests"]);
    for forked in [None, Some(OTHER)] {
        lab.bind("tests", &child, &own, forked);
        lab.assert_refused(&lab.run(&["start", "tests", "--session", "preserve"]), "tests", 1, "session_preserve_unavailable");
    }
}

/// A reset gives the seat a new session. The old mark must not let it take a transcript that names another seat.
#[test]
fn control_a_reset_ends_the_exemption() {
    let (lab, child) = Lab::forked("m56-reset");
    fs::write(lab.dir("bin").join("owners.json"), r#"{"tests": "arch"}"#).unwrap();
    lab.ok(&["agent", "reset", "tests", "--discard-session"]);
    let fresh = lab.launched("tests", 2);
    assert!(fresh != child && lab.launches("tests")[1]["forked"] == false);
    assert_ne!(lab.row("tests")["forked_session_id"], fresh.as_str(), "a reset seat is marked as a fork");
    lab.set("tests", json!({"forked_session_id": child}));
    lab.task("tests", &fresh, "after-reset");
    lab.task("tests", &fresh, "after-reset-again");
    lab.ok(&["stop"]);
    assert!(lab.row("tests")["session_id"].is_null(), "{}", lab.row("tests"));
    lab.assert_refused(&lab.reopen(), "tests", 2, "resume_not_ready before stop: tests");
}

#[track_caller]
fn assert_recovered(lab: &Lab, child: &str) {
    let row = lab.row("tests");
    assert_eq!((&row["session_id"], &row["forked_session_id"]), (&json!(child), &json!(child)), "not recovered: {row}");
}

/// The log's record of the launch that forked `tests`; an earlier release wrote it too.
#[track_caller]
fn assert_fork_launch_logged(lab: &Lab, child: &str) {
    let launches = lab.events("provider.worker.spawn_argv");
    assert!(launches.iter().any(|event| event["agent_id"] == "tests" && event["expected_session_id"] == child
        && event["argv"].as_array().unwrap().contains(&json!("--fork-session"))), "fixture: {launches:?}");
}

#[test]
fn a_running_fork_from_before_the_upgrade_is_recovered_by_its_next_message() {
    let (lab, child) = Lab::forked("m56-old-send");
    assert_fork_launch_logged(&lab, &child);
    lab.before_upgrade("tests", &child);
    lab.task("tests", &child, "after-upgrade");
    assert_recovered(&lab, &child);
}

#[test]
fn a_running_fork_from_before_the_upgrade_is_recovered_by_a_team_stop() {
    let (lab, child) = Lab::forked("m56-old-stop");
    assert_fork_launch_logged(&lab, &child);
    lab.before_upgrade("tests", &child);
    lab.ok(&["stop"]);
    assert_recovered(&lab, &child);
    let out = lab.reopen();
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    lab.assert_reopens("tests", &child, 2);
}

/// Only the exact launch proves a fork: this seat, this session, and the fork flag.
#[test]
fn control_an_old_row_without_its_own_fork_launch_on_record_stays_refused() {
    let (lab, child) = Lab::forked("m56-old-unproven");
    assert_fork_launch_logged(&lab, &child);
    let log = lab.ws.events_jsonl_path();
    let original = fs::read_to_string(&log).unwrap();
    for (field, value) in [("agent_id", json!("arch")), ("expected_session_id", json!(OTHER)), ("argv", json!(["claude"]))] {
        let edited = original.lines().map(|line| {
            let mut event: Value = serde_json::from_str(line).unwrap();
            if event["event"] == "provider.worker.spawn_argv" && event["agent_id"] == "tests" {
                event[field] = value.clone();
            }
            format!("{event}\n")
        });
        fs::write(&log, edited.collect::<String>()).unwrap();
        lab.before_upgrade("tests", &child);
        lab.task("tests", &child, &format!("wrong-{field}"));
        let row = lab.row("tests");
        assert!(row["session_id"].is_null() && row["forked_session_id"].is_null(), "accepted with the wrong {field}: {row}");
    }
    lab.ok(&["stop"]);
    lab.assert_refused(&lab.reopen(), "tests", 1, "resume_not_ready before stop: tests");
}

#[test]
fn control_an_old_fork_already_stopped_without_a_capture_stays_refused() {
    let (lab, child) = Lab::forked("m56-old-stopped");
    lab.ok(&["stop"]);
    assert_fork_launch_logged(&lab, &child);
    lab.before_upgrade("tests", &child);
    lab.assert_refused(&lab.reopen(), "tests", 1, "resume_not_ready before stop: tests");
}
