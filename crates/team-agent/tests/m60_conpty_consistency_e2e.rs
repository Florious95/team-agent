//! M60: a team's recorded backend is never swapped for tmux without a word (M59-1, M59-2, M59-3).
//! Every case drives the real binary through start and one more command on a private tmux server.
//! Workers are the built-in fake provider or a scripted Claude, so no model or credential is involved.
//!
//! real-machine isolation: each TestWorkspace has its own HOME, its own TMUX server directory and a
//! scrubbed caller environment (TMUX, TMUX_PANE, TEAM_AGENT_WORKSPACE and the other TEAM_AGENT_*).
//!
//! No public command creates a ConPTY team today: start has no --backend and quick-start is retired.
//! The cases therefore start a tmux team and rewrite its record to what annotate_runtime_transport
//! writes for ConPTY: transport.kind is "conpty" and there are no tmux_* fields. The tmux server that
//! the team was started on stays up, so a silent fallback is visible as a change on that server.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{quick_start_fake, run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const TEAM: &str = "m60";
const ADD: &[&str] = &["add-agent", "second", "Help out.", "--provider", "fake"];
const CLONE: &[&str] = &["agent", "clone", "first", "--as", "second"];
const FORK: &[&str] = &["agent", "fork", "first", "--as", "second"];

/// Records a turn in its transcript for every submitted message, as Claude Code does.
const CLAUDE: &str = r##"
import json, os, re, signal, sys, tty, uuid
from pathlib import Path

args = sys.argv[1:]
if "--version" in args:
    print("2.1.354 (Claude Code)")
    sys.exit(0)
if not sys.stdin.isatty():
    sys.exit(0)
signal.alarm(120)  # Bounded lifetime even if the owning test never cleans up.

def value(flag):
    return args[args.index(flag) + 1] if flag in args else None

session = value("--session-id") or value("--resume")
projects = Path(os.environ["HOME"], ".claude/projects", re.sub(r"[^a-zA-Z0-9]", "-", os.getcwd()))
projects.mkdir(parents=True, exist_ok=True)

def record(kind, **fields):
    return json.dumps({"parentUuid": None, "isSidechain": False, "type": kind, **fields, "uuid": str(uuid.uuid4()),
        "timestamp": "2026-12-25T00:00:00.000Z", "userType": "external", "entrypoint": "cli",
        "cwd": os.getcwd(), "sessionId": session, "version": "2.1.354"}) + "\n"

rule = "─" * 80
tty.setraw(0)
os.write(1, ("\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[H" + f"Claude Code v2.1.354\r\n\r\n{rule}\r\n❯ \r\n{rule}").encode())

PASTE = re.compile(rb"\x1b\[200~(.*?)\x1b\[201~", re.S)
pending = b""
while chunk := os.read(0, 65536):
    pending += chunk
    typed = PASTE.sub(b"", pending)
    if b"\x1b[200~" not in typed and b"\r" in typed:  # Enter outside a paste submits.
        text = (b"".join(PASTE.findall(pending)) or pending).decode(errors="replace").strip()
        with (projects / (session + ".jsonl")).open("a", encoding="utf-8") as out:
            out.write(record("user", message={"role": "user", "content": text}))
            out.write(record("attachment", attachment={"type": "prompt_snapshot", "systemPrompt": [value("--append-system-prompt")]}))
            out.write(record("assistant", message={"role": "assistant", "type": "message", "model": "claude-haiku-5-5",
                "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}))
        pending = b""
"##;

struct Lab {
    ws: TestWorkspace,
    path: String,
    /// The private tmux server the team was started on.
    socket: String,
}

impl Lab {
    /// A started tmux team with one fake seat, "first".
    fn fake(tag: &str) -> Self {
        let ws = TestWorkspace::new(tag).with_fake_spec(&["first"]);
        let started = quick_start_fake(&ws, TEAM);
        Self::started(ws, std::env::var("PATH").unwrap(), started)
    }

    /// A started tmux team with one Claude seat, "first", that has worked and can be forked.
    fn claude(tag: &str) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let root = ws.caller.as_ref().unwrap().root();
        let (bin, spec) = (root.join("m60-bin"), root.join("m60-spec"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(spec.join("agents")).unwrap();
        fs::write(bin.join("shim.py"), CLAUDE).unwrap();
        // macOS python3 re-executes itself and loses argv[0], which names the seat's provider.
        fs::write(bin.join("claude"), format!("#!/bin/bash\nexec -a claude /bin/bash -c 'python3 -I \"$@\"; exit $?' claude '{}' \"$@\"\n", bin.join("shim.py").display())).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(spec.join("TEAM.md"), format!("---\nname: {TEAM}\nobjective: \"Probe.\"\ndisplay_backend: none\nprovider: claude\ndangerously_skip_permissions: true\nauth_mode: subscription\n---\n\nReport results.\n")).unwrap();
        fs::write(spec.join("agents/first.md"), "---\nname: first\nrole: \"Execute the assigned tasks.\"\nprovider: claude\nmodel: claude-haiku-5-5\ndangerously_skip_permissions: true\ntools:\n  - mcp_team\n---\n\n# Role\n").unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let args = ["start", "--from", spec.to_str().unwrap(), "--workspace", ws.path().to_str().unwrap(), "--team", TEAM, "--json"];
        let started = run_ta_env(&ws, &args, &[("PATH", &path)]);
        let lab = Self::started(ws, path, started);
        let sent = lab.run(&["send", "first", "parent-task"]);
        assert_eq!(sent.exit_code, 0, "fixture: send: {}{}", sent.stdout, sent.stderr);
        let folder: String = lab.ws.path().to_str().unwrap().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let transcripts = lab.ws.caller.as_ref().unwrap().home().join(".claude/projects").join(folder);
        wait_for_or_panic("the parent's transcript", || fs::read_dir(&transcripts).is_ok_and(|mut files| files.next().is_some()), Duration::from_secs(10));
        lab
    }

    fn started(ws: TestWorkspace, path: String, started: TaResult) -> Self {
        assert_eq!(started.exit_code, 0, "fixture: start: {}{}", started.stdout, started.stderr);
        let socket = ws.read_state()["tmux_socket"].as_str().expect("fixture: a tmux team").to_owned();
        ws.register_owned_tmux_socket(Path::new(&socket));
        let lab = Self { ws, path, socket };
        assert_eq!(lab.windows(), ["first"], "fixture");
        lab
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let mut args = args.to_vec();
        args.extend(["--workspace", self.ws.path().to_str().unwrap(), "--team", TEAM, "--json"]);
        run_ta_env(&self.ws, &args, &[("PATH", &self.path)])
    }

    /// The windows on the team's tmux server; none once the server is gone.
    fn windows(&self) -> Vec<String> {
        let out = Command::new("tmux").args(["-S", &self.socket, "list-windows", "-a", "-F", "#{window_name}"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect()
    }

    /// Rewrites the record to a ConPTY team's.
    fn record_conpty(&self) {
        fn rewrite(team: &mut Value) {
            let team = team.as_object_mut().unwrap();
            team.insert("transport".into(), json!({"kind": "conpty", "source": "cli"}));
            for key in ["tmux_endpoint", "tmux_socket", "tmux_socket_source"] {
                team.remove(key);
            }
        }
        self.ws.mutate_state(|state| {
            rewrite(state);
            rewrite(&mut state["teams"][TEAM]);
        });
    }

    /// The older record of a workspace with a single team has no "teams" map.
    fn drop_teams_map(&self) {
        self.ws.mutate_state(|state| {
            state.as_object_mut().unwrap().remove("teams");
        });
    }

    fn spec(&self) -> PathBuf {
        self.ws.path().join(format!(".team/runtime/{TEAM}/team.spec.yaml"))
    }

    /// Edits runtime.backend in the team's spec, the only place a person can set it.
    fn set_spec_backend(&self, backend: &str) {
        let text = fs::read_to_string(self.spec()).unwrap();
        let line = "  backend: \"tmux\"\n";
        assert_eq!(text.matches(line).count(), 1, "fixture: {text}");
        fs::write(self.spec(), text.replace(line, &format!("  backend: \"{backend}\"\n"))).unwrap();
    }

    /// Stop only closes a session whose panes are alive, and the fake worker ends when it is told to.
    fn park(&self) {
        let out = Command::new("tmux").args(["-S", &self.socket, "respawn-pane", "-k", "-c"]).arg(self.ws.path())
            .args(["-t", ":first", "sleep", "60"]).output().unwrap();
        assert!(out.status.success(), "fixture: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// The command starts "second" on the team's tmux server.
    #[track_caller]
    fn assert_starts_second(&self, args: &[&str]) {
        let out = self.run(args);
        assert_eq!(out.exit_code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(self.windows(), ["first", "second"], "{args:?}: {}", out.stdout);
        assert_eq!(self.ws.read_state()["teams"][TEAM]["agents"]["second"]["status"], "running");
    }

    /// The command fails, says that the backend is why, and starts and records nothing.
    #[track_caller]
    fn assert_refuses_second(&self, args: &[&str], reason: &str) {
        let out = self.run(args);
        let state = self.ws.read_state();
        let got = format!("{args:?}: exit {}, windows {:?}, recorded endpoint {}: {}{}", out.exit_code, self.windows(), state["tmux_endpoint"], out.stdout, out.stderr);
        assert_eq!(self.windows(), ["first"], "a seat was started on tmux; {got}");
        assert_ne!(out.exit_code, 0, "{got}");
        assert!(out.stdout.to_lowercase().contains(reason), "the refusal does not name {reason:?}; {got}");
        assert!(state["teams"][TEAM]["agents"]["second"].is_null(), "{got}");
    }
}

// M59-1: a ConPTY team does not get a tmux seat.

#[test]
fn clone_on_a_conpty_team_is_refused() {
    let lab = Lab::fake("m60-a");
    lab.record_conpty();
    lab.assert_refuses_second(CLONE, "conpty");
}

#[test]
fn fork_on_a_conpty_team_is_refused() {
    let lab = Lab::claude("m60-b");
    lab.record_conpty();
    lab.assert_refuses_second(FORK, "conpty");
}

/// The add-agent command does not go through lifecycle::add_agent; clone does.
#[test]
fn control_add_agent_on_a_conpty_team_is_refused() {
    let lab = Lab::fake("m60-c");
    lab.record_conpty();
    lab.assert_refuses_second(ADD, "conpty");
}

#[test]
fn control_add_agent_and_clone_on_a_tmux_team_start_a_seat() {
    for (tag, args) in [("m60-d", ADD), ("m60-e", CLONE)] {
        Lab::fake(tag).assert_starts_second(args);
    }
}

#[test]
fn control_fork_on_a_tmux_team_starts_a_seat() {
    Lab::claude("m60-f").assert_starts_second(FORK);
}

// M59-2: stopping a ConPTY team.

/// Whether stop may fall back to tmux here is open, so both answers pass: refuse and leave the tmux
/// session alone, or fall back and say so in the receipt or in events.jsonl.
#[test]
fn stop_on_a_conpty_team_without_a_teams_map_is_not_silently_a_tmux_stop() {
    let lab = Lab::fake("m60-g");
    lab.park();
    lab.record_conpty();
    lab.drop_teams_map();
    let out = lab.run(&["stop"]);
    let refused = out.exit_code != 0 && lab.windows() == ["first"];
    let events = fs::read_to_string(lab.ws.events_jsonl_path()).unwrap();
    let recorded = [&out.stdout, &out.stderr, &events].iter().any(|text| text.to_lowercase().contains("conpty"));
    assert!(refused || recorded, "exit {}, windows left {:?}, and nothing mentions conpty: {}{}", out.exit_code, lab.windows(), out.stdout, out.stderr);
}

#[test]
fn control_stop_on_a_conpty_team_with_a_teams_map_is_refused() {
    let lab = Lab::fake("m60-h");
    lab.park();
    lab.record_conpty();
    let out = lab.run(&["stop"]);
    assert_ne!(out.exit_code, 0, "{}", out.stdout);
    assert!(out.stdout.contains("mux unavailable on ConPty"), "{}", out.stdout);
    assert_eq!(lab.windows(), ["first"], "{}", out.stdout);
}

#[test]
fn control_stop_on_a_tmux_team_closes_it() {
    for (tag, teams_map) in [("m60-i", true), ("m60-j", false)] {
        let lab = Lab::fake(tag);
        lab.park();
        if !teams_map {
            lab.drop_teams_map();
        }
        let out = lab.run(&["stop"]);
        assert_eq!(out.exit_code, 0, "teams map {teams_map}: {}{}", out.stdout, out.stderr);
        assert!(lab.windows().is_empty(), "teams map {teams_map}: {}", out.stdout);
    }
}

// M59-3: runtime.backend in the team's spec. No runtime implements "pty", and the factory refuses it.

#[test]
fn add_agent_does_not_run_a_pty_spec_on_tmux() {
    let lab = Lab::fake("m60-k");
    lab.set_spec_backend("pty");
    lab.assert_refuses_second(ADD, "backend");
}

#[test]
fn clone_does_not_run_a_conpty_spec_on_tmux() {
    let lab = Lab::fake("m60-l");
    lab.set_spec_backend("conpty");
    lab.assert_refuses_second(CLONE, "backend");
}

#[test]
fn control_add_agent_does_not_run_a_conpty_spec_on_tmux() {
    let lab = Lab::fake("m60-m");
    lab.set_spec_backend("conpty");
    lab.assert_refuses_second(ADD, "backend");
}
