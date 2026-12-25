//! M60: a team's recorded or declared backend is refused or used, never swapped for tmux without a word
//! (M59-1, M59-2, M59-3), and a refused seat leaves nothing behind: no window, no row, no spec change, no name taken.
//! lifecycle::add_agent has no public command, so its cases call the library from inside a private pane; every other
//! case drives the real binary. control_* cases hold today and must keep holding; every other case is RED on def228e6.
//!
//! r6-hermetic-static-guard, real-machine isolation: each case has its own HOME, its own TMUX server directory and a
//! scrubbed caller environment (TMUX, TMUX_PANE, TEAM_AGENT_WORKSPACE and the other TEAM_AGENT_*).
//! Workers are the built-in fake provider or scripted Claude and Pi programs, so no model or credential is involved.
//!
//! No public command creates a ConPTY team today. The cases start a tmux team and rewrite its record to what
//! annotate_runtime_transport writes for ConPTY. The team's tmux server stays up, so a fallback shows as a new window.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::hermetic_guard::{EnvOverride, HermeticTestEnv};
use framework::{run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use team_agent::model::ids::AgentId;
use team_agent::model::{spec::validate_spec, yaml};
use team_agent::transport::BackendKind;
use team_agent::transport_factory::{resolve_transport, TransportFactoryError, TransportFactoryInput, TransportPurpose};

const TEAM: &str = "m60";
const CLONE: &[&str] = &["agent", "clone", "first", "--as", "second"];
const FORK: &[&str] = &["agent", "fork", "first", "--as", "second"];
const STATE_REFUSAL: &str = "backend_kind_mismatch: state.transport.kind=\"conpty\"";
const SPEC_REFUSAL: &str = "/runtime/backend: invalid backend";
const PI_SESSION: &str = "652756ea-aaee-4437-a30f-40c5606826d5";

/// Answers the version and catalog probes, then stays in its pane.
const PI: &str = "#!/bin/sh\ncase \"$1\" in\n--version) echo 0.87.1; exit 0 ;;\n--list-models) printf 'provider model\\nteam-agent qwen3.8-27b\\n'; exit 0 ;;\nesac\n[ -t 0 ] && exec sleep 120\n";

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
    env: Vec<(&'static str, String)>,
    home: PathBuf,
    /// The private tmux server the team was started on.
    socket: String,
    /// Held by cases that call the library in this process.
    _terminal: Option<(EnvOverride, HermeticTestEnv)>,
}

impl Lab {
    /// A started tmux team with one seat, "first", driven through the binary.
    fn cli(tag: &str, provider: &str, model: &str, program: Option<&str>) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let caller = ws.caller.as_ref().unwrap();
        let (home, bin) = (caller.home().to_path_buf(), caller.root().join("m60-bin"));
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("shim.py"), CLAUDE).unwrap();
        if let Some(program) = program {
            fs::write(bin.join(provider), program).unwrap();
            fs::set_permissions(bin.join(provider), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        Self::start(ws, vec![("PATH", path)], home, None, provider, model)
    }

    fn fake(tag: &str) -> Self {
        Self::cli(tag, "fake", "fake", None)
    }

    /// "first" is a scripted Claude that has worked and can be forked.
    fn claude(tag: &str) -> Self {
        // macOS python3 re-executes itself and loses argv[0], which names the seat's provider.
        let program = "#!/bin/bash\nexec -a claude /bin/bash -c 'python3 -I \"$@\"; exit $?' claude \"$(dirname \"$0\")/shim.py\" \"$@\"\n";
        let lab = Self::cli(tag, "claude", "claude-haiku-5-5", Some(program));
        let sent = lab.run(&["send", "first", "parent-task"]);
        assert_eq!(sent.exit_code, 0, "fixture: send: {}{}", sent.stdout, sent.stderr);
        let folder: String = lab.ws.path().to_str().unwrap().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let transcripts = lab.home.join(".claude/projects").join(folder);
        wait_for_or_panic("the parent's transcript", || fs::read_dir(&transcripts).is_ok_and(|mut files| files.next().is_some()), Duration::from_secs(10));
        lab
    }

    /// "first" is a scripted Pi whose captured session file is written here.
    fn pi(tag: &str) -> Self {
        let lab = Self::cli(tag, "pi", "team-agent/qwen3.8-27b", Some(PI));
        let root = PathBuf::from(lab.row("first")["claude_projects_root"].as_str().expect("fixture: a Pi session root"));
        let session = root.join("2026/12/24/first.jsonl");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        let session = session.canonicalize().unwrap_or(session);
        let head = json!({"type": "session", "version": 3, "id": PI_SESSION, "timestamp": "2026-12-24T00:00:00.000Z", "cwd": lab.ws.path()});
        let turn = json!({"type": "message", "id": "entry-1", "parentId": null, "timestamp": "2026-12-24T00:00:01.000Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "parent-task"}]}});
        fs::write(&session, format!("{head}\n{turn}\n")).unwrap();
        lab.edit_team(|team| {
            for (key, value) in [("session_id", json!(PI_SESSION)), ("rollout_path", json!(session.canonicalize().unwrap())),
                ("captured_at", json!("2026-12-24T00:00:02Z")), ("captured_via", json!("session_scan")),
                ("capture_state", json!("captured")), ("spawn_cwd", json!(lab.ws.path()))] {
                team["agents"]["first"][key] = value;
            }
        });
        lab
    }

    /// A fake team whose leader is this process's own pane, for direct library calls.
    /// Call only after HermeticTestEnv::rerun_in_terminal() has returned false.
    fn in_process(tag: &str) -> Self {
        let env = HermeticTestEnv::enter_with_leader(tag);
        let ws = TestWorkspace::new(tag);
        let tmux_root = env.with_env("TMUX_TMPDIR", ws.tmux_root.path().to_str().unwrap());
        let vars = ["HOME", "PATH", "TMUX", "TMUX_PANE"].map(|key| (key, std::env::var(key).unwrap())).to_vec();
        let home = env.home().to_path_buf();
        Self::start(ws, vars, home, Some((tmux_root, env)), "fake", "fake")
    }

    fn start(ws: TestWorkspace, env: Vec<(&'static str, String)>, home: PathBuf, terminal: Option<(EnvOverride, HermeticTestEnv)>, provider: &str, model: &str) -> Self {
        fs::create_dir_all(ws.path().join("agents")).unwrap();
        fs::write(ws.path().join("TEAM.md"), format!("---\nname: {TEAM}\nobjective: Probe.\ndisplay_backend: none\nprovider: {provider}\nauth_mode: subscription\ndangerously_skip_permissions: true\n---\n\nReport results.\n")).unwrap();
        fs::write(ws.path().join("agents/first.md"), role("first", provider, model)).unwrap();
        let mut lab = Self { ws, env, home, socket: String::new(), _terminal: terminal };
        let started = lab.run(&["start", "--from", lab.ws.path().to_str().unwrap()]);
        assert_eq!(started.exit_code, 0, "fixture: start: {}{}", started.stdout, started.stderr);
        lab.socket = lab.ws.read_state()["tmux_socket"].as_str().expect("fixture: a tmux team").to_owned();
        lab.ws.register_owned_tmux_socket(Path::new(&lab.socket));
        assert_eq!(lab.windows(), ["first"], "fixture");
        lab
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let env: Vec<_> = self.env.iter().map(|(key, value)| (*key, value.as_str())).collect();
        run_ta_env(&self.ws, &[args, &["--workspace", self.ws.path().to_str().unwrap(), "--team", TEAM, "--json"]].concat(), &env)
    }

    fn add_agent(&self, role_file: &Path) -> Result<(), String> {
        team_agent::lifecycle::add_agent(self.ws.path(), &AgentId::new("second"), role_file, false, Some(TEAM))
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// A role file for "second", outside the team's agents folder.
    fn role_file(&self) -> PathBuf {
        let path = self.ws.path().join("second.md");
        fs::write(&path, role("second", "fake", "fake")).unwrap();
        path
    }

    /// The windows on the team's tmux server; none once the server is gone.
    fn windows(&self) -> Vec<String> {
        let out = Command::new("tmux").args(["-S", &self.socket, "list-windows", "-a", "-F", "#{window_name}"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect()
    }

    fn row(&self, agent: &str) -> Value {
        self.ws.read_state()["teams"][TEAM]["agents"][agent].clone()
    }

    /// Edits the team in both places where the state records it.
    fn edit_team(&self, edit: impl Fn(&mut Value)) {
        self.ws.mutate_state(|state| {
            edit(state);
            if let Some(team) = state.pointer_mut(&format!("/teams/{TEAM}")) {
                edit(team);
            }
        });
    }

    /// Rewrites the record to a ConPTY team's.
    fn record_conpty(&self) {
        self.edit_team(|team| {
            team["transport"] = json!({"kind": "conpty", "source": "cli"});
            for key in ["tmux_endpoint", "tmux_socket", "tmux_socket_source"] {
                team.as_object_mut().unwrap().remove(key);
            }
        });
    }

    /// Puts the tmux record back without touching any seat.
    fn record_tmux(&self) {
        self.edit_team(|team| {
            team["transport"] = json!({"kind": "tmux", "source": "cli"});
            team["tmux_endpoint"] = json!(self.socket);
            team["tmux_socket"] = json!(self.socket);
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
    fn set_spec_backend(&self, from: &str, to: &str) {
        let text = fs::read_to_string(self.spec()).unwrap();
        let line = format!("  backend: \"{from}\"\n");
        assert_eq!(text.matches(&line).count(), 1, "fixture: {text}");
        fs::write(self.spec(), text.replace(&line, &format!("  backend: \"{to}\"\n"))).unwrap();
    }

    /// Stop only closes a session whose panes are alive, and the fake worker ends when it is told to.
    fn park(&self) {
        let out = Command::new("tmux").args(["-S", &self.socket, "respawn-pane", "-k", "-c"]).arg(self.ws.path())
            .args(["-t", ":first", "sleep", "60"]).output().unwrap();
        assert!(out.status.success(), "fixture: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// The refusal names its reason, and nothing of "second" was started, recorded or left on disk.
    #[track_caller]
    fn assert_nothing_happened(&self, result: Result<(), String>, reason: &str, spec: Option<&[u8]>) {
        let state = self.ws.read_state();
        let rows = [&state["agents"]["second"], &state["teams"][TEAM]["agents"]["second"]];
        let got = format!("result {result:?}; windows {:?}; rows {rows:?}", self.windows());
        assert_eq!(self.windows(), ["first"], "a seat was started on tmux; {got}");
        let error = result.expect_err("the command must be refused");
        assert!(error.contains(reason), "the refusal does not name {reason:?}; {got}");
        for row in rows {
            assert!(!matches!(row["status"].as_str(), Some("reserved" | "starting" | "running")), "the name stays taken; {got}");
        }
        assert_eq!(fs::read(self.spec()).ok().as_deref(), spec, "the spec changed; {got}");
        for left in [".team/dynamic-role-files/second.md", &format!(".team/runtime/pi/{TEAM}/second")] {
            assert!(!self.ws.path().join(left).exists(), "{left} was left behind; {got}");
        }
        if reason == STATE_REFUSAL {
            assert!(rows.iter().all(|row| row.is_null()), "a refusal before the reservation writes no row; {got}");
            for key in ["tmux_endpoint", "tmux_socket"] {
                assert!(state[key].is_null() && state["teams"][TEAM][key].is_null(), "a {key} was recorded; {got}");
            }
        }
    }

    #[track_caller]
    fn assert_refuses(&self, args: &[&str], reason: &str) {
        let spec = fs::read(self.spec()).unwrap();
        self.assert_nothing_happened(outcome(self.run(args)), reason, Some(&spec));
    }

    /// The seat starts on the team's tmux server.
    #[track_caller]
    fn assert_starts(&self, result: Result<(), String>) {
        assert_eq!(result, Ok(()));
        assert_eq!(self.windows(), ["first", "second"]);
        assert_eq!(self.row("second")["status"], "running");
    }
}

fn role(name: &str, provider: &str, model: &str) -> String {
    format!("---\nname: {name}\nrole: Probe seat\nprovider: {provider}\nmodel: {model}\nauth_mode: subscription\ndangerously_skip_permissions: true\ntools:\n  - mcp_team\n---\n\n# Role\n")
}

/// The JSON receipt escapes the quotes that the reason contains.
fn outcome(out: TaResult) -> Result<(), String> {
    let text = format!("{}{}", out.stdout, out.stderr);
    if out.exit_code == 0 { Ok(()) } else { Err(text.replace("\\\"", "\"")) }
}

// M59-1: a team recorded as ConPTY does not get a tmux seat.

#[test]
#[serial_test::serial(env)]
fn add_agent_refuses_a_conpty_team_before_reserving_the_name() {
    if HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let lab = Lab::in_process("m60-a");
    let (role_file, spec) = (lab.role_file(), fs::read(lab.spec()).unwrap());
    lab.record_conpty();
    lab.assert_nothing_happened(lab.add_agent(&role_file), STATE_REFUSAL, Some(&spec));
    lab.record_tmux();
    lab.assert_starts(lab.add_agent(&role_file));
}

/// Without a team spec no team is selectable, and add_agent works from TEAM.md in the workspace.
#[test]
#[serial_test::serial(env)]
fn add_agent_from_team_md_alone_refuses_a_conpty_team_before_reserving_the_name() {
    if HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let lab = Lab::in_process("m60-b");
    let role_file = lab.role_file();
    fs::remove_file(lab.spec()).unwrap();
    lab.record_conpty();
    lab.assert_nothing_happened(lab.add_agent(&role_file), STATE_REFUSAL, None);
    lab.record_tmux();
    lab.assert_starts(lab.add_agent(&role_file));
}

#[test]
#[serial_test::serial(env)]
fn control_add_agent_starts_a_seat_on_a_tmux_team_with_and_without_a_spec() {
    if HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    for (tag, with_spec) in [("m60-c", true), ("m60-d", false)] {
        let lab = Lab::in_process(tag);
        if !with_spec {
            fs::remove_file(lab.spec()).unwrap();
        }
        lab.assert_starts(lab.add_agent(&lab.role_file()));
    }
}

/// The name is reserved before the role file is read, so this failure has a reservation to release.
#[test]
#[serial_test::serial(env)]
fn add_agent_that_fails_after_the_reservation_frees_the_name() {
    if HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let lab = Lab::in_process("m60-e");
    let spec = fs::read(lab.spec()).unwrap();
    let missing = lab.ws.path().join("missing.md");
    for _ in 0..2 {
        lab.assert_nothing_happened(lab.add_agent(&missing), "role file not found", Some(&spec));
    }
    lab.assert_starts(lab.add_agent(&lab.role_file()));
}

#[test]
fn clone_on_a_conpty_team_is_refused_and_the_name_stays_free() {
    let lab = Lab::fake("m60-f");
    lab.record_conpty();
    lab.assert_refuses(CLONE, STATE_REFUSAL);
    lab.record_tmux();
    lab.assert_starts(outcome(lab.run(CLONE)));
}

#[test]
fn claude_fork_on_a_conpty_team_is_refused_and_the_name_stays_free() {
    let lab = Lab::claude("m60-g");
    lab.record_conpty();
    lab.assert_refuses(FORK, STATE_REFUSAL);
    lab.record_tmux();
    lab.assert_starts(outcome(lab.run(FORK)));
}

#[test]
fn control_pi_fork_on_a_conpty_team_is_refused() {
    let lab = Lab::pi("m60-h");
    lab.record_conpty();
    lab.assert_refuses(FORK, STATE_REFUSAL);
}

#[test]
fn control_clone_and_forks_on_a_tmux_team_start_a_seat() {
    for (lab, args) in [(Lab::fake("m60-i"), CLONE), (Lab::claude("m60-j"), FORK), (Lab::pi("m60-k"), FORK)] {
        lab.assert_starts(outcome(lab.run(args)));
    }
}

// M59-2: stopping a team recorded as ConPTY.

fn assert_stop_is_refused(lab: &Lab, reason: &str) {
    lab.park();
    lab.record_conpty();
    let before = lab.ws.read_state();
    let out = lab.run(&["stop"]);
    let got = format!("exit {}, windows {:?}: {}{}", out.exit_code, lab.windows(), out.stdout, out.stderr);
    assert_eq!(lab.windows(), ["first"], "the tmux session was closed; {got}");
    assert_eq!(out.exit_code, 1, "{got}");
    assert_eq!(serde_json::from_str::<Value>(&out.stdout).expect(&got)["ok"], false, "{got}");
    assert!(out.stdout.contains(reason), "the refusal does not name {reason:?}; {got}");
    let after = lab.ws.read_state();
    for key in ["transport", "session_name", "agents", "teams"] {
        assert_eq!(after[key], before[key], "a refused stop changed {key}; {got}");
    }
}

#[test]
fn stop_on_a_conpty_team_without_a_teams_map_is_refused() {
    let lab = Lab::fake("m60-l");
    lab.drop_teams_map();
    assert_stop_is_refused(&lab, "conpty backend requires team_key");
}

#[test]
fn control_stop_on_a_conpty_team_with_a_teams_map_is_refused() {
    assert_stop_is_refused(&Lab::fake("m60-m"), "mux unavailable on ConPty");
}

/// A recorded tmux endpoint says where the seats are, whatever the kind beside it says.
#[test]
fn control_stop_closes_a_team_that_has_a_tmux_endpoint() {
    for (tag, teams_map, kind) in [("m60-n", true, "tmux"), ("m60-o", false, "tmux"), ("m60-p", false, "conpty")] {
        let lab = Lab::fake(tag);
        lab.park();
        lab.edit_team(|team| team["transport"]["kind"] = json!(kind));
        if !teams_map {
            lab.drop_teams_map();
        }
        let out = lab.run(&["stop"]);
        assert_eq!(out.exit_code, 0, "teams map {teams_map}, {kind}: {}{}", out.stdout, out.stderr);
        assert!(lab.windows().is_empty(), "teams map {teams_map}, {kind}: {}", out.stdout);
    }
}

// M59-3: runtime.backend in the team's spec is "tmux" or an error, before anything is written.

fn assert_foreign_spec_is_refused(lab: &Lab, args: &[&str]) {
    let mut current = "tmux";
    for backend in ["pty", "conpty"] {
        lab.set_spec_backend(current, backend);
        current = backend;
        // The second try gives the same reason, not "agent id already exists".
        for _ in 0..2 {
            lab.assert_refuses(args, SPEC_REFUSAL);
        }
    }
    lab.set_spec_backend(current, "tmux");
    lab.assert_starts(outcome(lab.run(args)));
}

#[test]
fn clone_validates_the_spec_before_writing_it() {
    assert_foreign_spec_is_refused(&Lab::fake("m60-q"), CLONE);
}

#[test]
fn claude_fork_validates_the_spec_before_writing_it() {
    assert_foreign_spec_is_refused(&Lab::claude("m60-r"), FORK);
}

#[test]
fn pi_fork_validates_the_spec_before_writing_it() {
    assert_foreign_spec_is_refused(&Lab::pi("m60-s"), FORK);
}

fn spec_errors(backend: &str) -> Option<String> {
    let text = include_str!("../src/model/testdata/team.spec.yaml");
    let line = "  backend: tmux\n";
    assert_eq!(text.matches(line).count(), 1, "fixture");
    let spec = yaml::loads(&text.replace(line, &format!("  backend: {backend}\n"))).unwrap();
    validate_spec(&spec, &std::env::temp_dir()).err().map(|error| error.to_string())
}

#[test]
fn the_spec_validator_refuses_pty() {
    assert!(spec_errors("pty").is_some_and(|error| error.contains(SPEC_REFUSAL)), "{:?}", spec_errors("pty"));
}

#[test]
fn control_the_spec_validator_accepts_tmux_and_refuses_conpty() {
    assert_eq!(spec_errors("tmux"), None);
    assert!(spec_errors("conpty").is_some_and(|error| error.contains(SPEC_REFUSAL)), "{:?}", spec_errors("conpty"));
}

#[test]
fn the_published_schema_accepts_only_tmux() {
    let schema: Value = serde_json::from_str(include_str!("../../../schemas/team.schema.json")).unwrap();
    assert_eq!(schema["properties"]["runtime"]["properties"]["backend"]["enum"], json!(["tmux"]));
}

/// The factory's own literal is wider than the spec's: "conpty" stays for a direct caller.
#[test]
fn control_the_transport_factory_takes_a_direct_conpty_literal_and_refuses_pty() {
    let workspace = std::env::temp_dir();
    let resolve = |literal| {
        let mut input = TransportFactoryInput::new(&workspace, TransportPurpose::Launch).with_team_key(Some(TEAM));
        input.spec_backend_literal = Some(literal);
        resolve_transport(input)
    };
    let conpty = resolve("conpty").unwrap();
    assert_eq!((conpty.kind, conpty.source), (BackendKind::ConPty, "spec.runtime.backend"));
    assert!(matches!(resolve("pty"), Err(TransportFactoryError::UnsupportedSpecBackendLiteral { literal }) if literal == "pty"));
}
