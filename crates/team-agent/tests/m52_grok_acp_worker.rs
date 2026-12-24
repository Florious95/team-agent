//! M52 · the `grok_acp` worker through the public command (backend:host-contract/grok-acp-worker).
//!
//! A scripted `grok` (the shared ACP peer behind a native launcher) and a user wrapper ahead of it
//! are on PATH. Everything is judged by receipts, by what the peer received, and by what is left.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "e2e/framework.rs"]
pub mod framework;
use framework::{assert_stored_not_delivered, run_ta_env, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, process::Command, time::Duration};

const ID: &str = "grok_acp";
const SEAT: &str = "m52-seat";
const ROLE: &str = "M52-STANDING-DUTY";
const VERSION: &str = "grok 2.0.25 (d45bc0d81417, public 1.0.116) [unified]";
const PEER: &str = include_str!("fixtures/m52/fake_acp.py");
/// The verified image must be a native file, so a launcher owns the pipes and runs the peer beside it.
const LAUNCHER: &str = r#"
#include <signal.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>
static pid_t child;
static void forward(int s) { if (child > 0) kill(child, s); }
int main(int argc, char **argv) {
    char **a = calloc(argc + 2, sizeof *a);
    a[0] = "python3"; a[1] = PEER;
    for (int i = 1; i < argc; i++) a[i + 1] = argv[i];
    signal(SIGTERM, forward);
    if (!(child = fork())) { signal(SIGTERM, SIG_DFL); execvp(a[0], a); _exit(127); }
    int s;
    while (waitpid(child, &s, 0) < 0) {}
    return WIFEXITED(s) ? WEXITSTATUS(s) : 128 + WTERMSIG(s);
}
"#;

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn alive(pid: u64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).output().unwrap().status.success()
}

fn chunk() -> Value {
    json!({"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}})
}

struct Rig {
    ws: TestWorkspace,
    peer: PathBuf,
    wrapper: PathBuf,
}

impl Rig {
    fn new(tag: &str, mut script: Value) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let (peer, wrapper) = (ws.path().join("fake/native"), ws.path().join("fake/wrapper"));
        fs::create_dir_all(&peer).unwrap();
        fs::create_dir_all(&wrapper).unwrap();
        fs::write(peer.join("peer.py"), PEER).unwrap();
        fs::write(peer.join("launcher.c"), LAUNCHER).unwrap();
        let built = Command::new("cc")
            .arg(format!("-DPEER=\"{}\"", peer.join("peer.py").display()))
            .args(["-o", "grok", "launcher.c"]).current_dir(&peer).output().expect("cc");
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
        executable(&wrapper.join("grok"), &format!(
            "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$GROK_HOME\" \"$GROK_DISABLE_AUTOUPDATER\" \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            wrapper.join("log").display(), peer.join("grok").display()));
        script.as_object_mut().unwrap().entry("version").or_insert(json!(VERSION));
        let rig = Self { ws, peer, wrapper };
        rig.script(&script);
        rig
    }

    fn script(&self, script: &Value) {
        fs::write(self.peer.join("acp.json"), script.to_string()).unwrap();
    }

    fn grok_home(&self) -> PathBuf {
        self.ws.path().join("fake/grok-home")
    }

    fn ta(&self, args: &[&str]) -> TaResult {
        // A real installation on the test host must never be reached.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let host = std::env::split_paths(&path).filter(|dir| !dir.join("grok").exists());
        let path = std::env::join_paths([self.wrapper.clone(), self.peer.clone()].into_iter().chain(host)).unwrap();
        run_ta_env(&self.ws, args, &[
            ("PATH", path.to_str().unwrap()),
            ("GROK_HOME", self.grok_home().to_str().unwrap()),
            ("XAI_API_KEY", "not-a-key"),
            ("GROK_API_KEY", "not-a-key"),
        ])
    }

    fn try_start(&self, bypass: &str) -> TaResult {
        self.ta(&["start", SEAT, "--provider", ID, "--model", "m1", "--bypass", bypass, "--role", ROLE, "--json"])
    }

    #[track_caller]
    fn start(&self, bypass: &str) {
        let out = self.try_start(bypass);
        assert!(out.is_success(), "start: {} {}\npeer: {:?}", out.stdout, out.stderr, self.log());
    }

    #[track_caller]
    fn send(&self, text: &str, extra: &[&str]) -> TaResult {
        let out = self.ta(&[&["send", SEAT, text, "--detail", "--json"], extra].concat());
        assert!(out.is_success(), "send: {} {}", out.stdout, out.stderr);
        out
    }

    #[track_caller]
    fn deliver(&self, text: &str) -> Value {
        let receipt = self.send(text, &[]).json();
        assert_accepted(&receipt);
        receipt
    }

    /// The turn before this one may still be ending; busy mail then drains by itself.
    #[track_caller]
    fn wait_idle_and_deliver(&self, text: &str) {
        let before = self.prompts().len();
        self.send(text, &[]);
        assert!(self.wait_prompts(before + 1)[before].contains(text));
    }

    fn go(&self, gate: &str) {
        fs::write(self.peer.join(gate), "").unwrap();
    }

    /// The peer's log; a line still being written is left for the next read.
    fn log(&self) -> Vec<Value> {
        fs::read_to_string(self.peer.join("acp.log")).unwrap_or_default().lines()
            .filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    fn requests(&self, method: &str) -> Vec<Value> {
        self.log().into_iter().filter(|e| e["in"]["method"] == method).map(|e| e["in"]["params"].clone()).collect()
    }

    fn prompts(&self) -> Vec<String> {
        self.requests("session/prompt").iter().map(|p| {
            p["prompt"].as_array().unwrap().iter().filter_map(|part| part["text"].as_str()).collect()
        }).collect()
    }

    #[track_caller]
    fn wait_prompts(&self, count: usize) -> Vec<String> {
        wait_for_or_panic(&format!("{count} prompts at the peer"), || self.prompts().len() >= count, Duration::from_secs(15));
        self.prompts()
    }

    /// Starts of the worker itself, not of its version answer.
    fn launches(&self) -> Vec<Value> {
        self.log().into_iter().filter(|e| e["argv"].as_array().is_some_and(|a| a.iter().any(|v| v == "stdio"))).collect()
    }

    fn endpoint(&self) -> Option<Value> {
        let located = self.ta(&["locate", "--workspace", self.ws.path().to_str().unwrap(), "--json"]);
        located.json()["endpoints"].as_array()?.iter().find(|e| e["agent"] == SEAT).cloned()
    }

    /// (GROK_HOME, GROK_DISABLE_AUTOUPDATER, argv) of every run, as the user's wrapper saw them.
    fn wrapped(&self) -> Vec<(String, String, String)> {
        fs::read_to_string(self.wrapper.join("log")).unwrap_or_default().lines().map(|line| {
            let mut parts = line.splitn(3, '|').map(String::from);
            (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap())
        }).collect()
    }

    /// A start that must fail before any mail, leave nothing behind and never open the terminal UI.
    #[track_caller]
    fn assert_start_refused(&self, out: &TaResult) -> String {
        let text = self.assert_refused_for_cause(out);
        assert!(text.contains(ID), "the refusal names {ID}: {text}");
        text
    }

    /// Discovery refusals owe the cause, not the provider ID.
    #[track_caller]
    fn assert_refused_for_cause(&self, out: &TaResult) -> String {
        let text = format!("{}{}", out.stdout, out.stderr);
        assert!(!out.is_success(), "{text}");
        assert!(!text.contains("launch is unverified"), "refused for its own reason: {text}");
        assert!(!text.contains(self.peer.to_str().unwrap()), "an install path leaked: {text}");
        assert_eq!(self.prompts(), Vec::<String>::new(), "business mail before readiness");
        self.assert_no_terminal_ui();
        assert_eq!(self.endpoint(), None, "a refused seat is not published");
        self.assert_nothing_runs(None);
        text
    }

    #[track_caller]
    fn assert_no_terminal_ui(&self) {
        for (_, _, argv) in self.wrapped() {
            assert!(argv == "--version" || argv.ends_with(" stdio"), "not a protocol start: grok {argv}");
        }
    }

    /// Whether the seat's own process and terminal pane are gone.
    #[track_caller]
    fn assert_nothing_runs(&self, pane: Option<Value>) {
        for entry in self.launches() {
            assert!(!alive(entry["pid"].as_u64().unwrap()), "left behind: {entry}");
        }
        if let Some(pane) = pane {
            let out = Command::new("tmux").args(["-S", pane["socket"].as_str().unwrap(), "list-panes", "-a", "-F", "#{pane_id}"]).output().unwrap();
            let live = String::from_utf8_lossy(&out.stdout).lines().any(|id| pane["pane_id"] == id);
            assert!(!live, "the pane outlived the seat: {pane}");
        }
    }
}

/// Stop first: a tool server that outlives its workspace would write part of it back.
impl Drop for Rig {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.ta(&["stop", SEAT, "--json"]);
        }
    }
}

#[track_caller]
fn assert_accepted(receipt: &Value) {
    for (key, value) in [("ok", json!(true)), ("route", json!(ID)), ("submission", json!("accepted")),
        ("live", json!(true)), ("disposition", json!("started")), ("delivery", json!("native"))] {
        assert_eq!(receipt[key], value, "{key}: {receipt}");
    }
}

/// The options the relay chose for the peer's first `count` permission requests.
#[track_caller]
fn answers(rig: &Rig, count: usize) -> Vec<Value> {
    let read = || rig.log().iter().filter(|e| e["in"].get("method").is_none())
        .filter_map(|e| e["in"]["result"]["outcome"].get("optionId").cloned()).collect::<Vec<_>>();
    wait_for_or_panic("permission answers", || read().len() >= count, Duration::from_secs(15));
    read()
}

#[test]
fn a_seat_starts_through_the_users_wrapper_with_its_team_context_in_the_session() {
    let rig = Rig::new("m52-g-start", json!({}));
    let out = rig.try_start("true");
    assert!(out.is_success(), "{} {}", out.stdout, out.stderr);
    assert!(!out.stdout.contains(rig.peer.to_str().unwrap()), "an install path leaked: {}", out.stdout);

    let launches = rig.launches();
    assert_eq!(launches.len(), 1, "{launches:?}");
    assert_eq!(launches[0]["argv"], json!(["agent", "--no-leader", "-m", "m1", "--always-approve", "stdio"]));
    assert_eq!(launches[0]["cwd"], json!(rig.ws.path()));
    let env = launches[0]["env_keys"].as_array().unwrap();
    for key in ["XAI_API_KEY", "GROK_API_KEY"] {
        assert!(!env.contains(&json!(key)), "{key} reached the worker");
    }
    let worker = rig.wrapped().into_iter().find(|(_, _, argv)| argv.ends_with(" stdio")).expect("the wrapper is on the route");
    assert_eq!((worker.0.as_str(), worker.1.as_str()), (rig.grok_home().to_str().unwrap(), "1"), "{worker:?}");
    rig.assert_no_terminal_ui();

    let sessions = rig.requests("session/new");
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["cwd"], json!(rig.ws.path()));
    assert!(sessions[0]["_meta"]["rules"].as_str().is_some_and(|rules| rules.contains(ROLE)), "{}", sessions[0]);
    let servers = sessions[0]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.iter().map(|s| &s["name"]).collect::<Vec<_>>(), ["team_orchestrator"]);
    assert_eq!(rig.prompts(), Vec::<String>::new(), "a start sends no task");
    assert_eq!(rig.requests("authenticate"), Vec::<Value>::new());
    assert!(!rig.grok_home().exists(), "the user's Grok home was written");
    assert!(!rig.ws.path().join(".grok").exists(), "project Grok configuration was written");
}

#[test]
fn a_seat_without_bypass_allows_only_the_team_server_and_refuses_other_requests() {
    let ask = json!({"permission": [{"optionId": "yes", "kind": "allow_once"}, {"optionId": "always", "kind": "allow_always"}, {"optionId": "no", "kind": "reject_once"}]});
    let tool = json!({"tool": {"name": "send_message", "arguments": {"to": "leader", "content": "team tool works"}}});
    let rig = Rig::new("m52-g-ask", json!({"turns": [[ask, chunk()], [tool, chunk()]]}));
    rig.start("false");
    assert_eq!(rig.launches()[0]["argv"], json!(["--permission-mode", "default", "--allow", "MCPTool(team_orchestrator__*)",
        "agent", "--no-leader", "-m", "m1", "stdio"]));
    rig.deliver("needs confirmation");
    assert_eq!(answers(&rig, 1), ["no"]);
    // The refusal ends that turn only: the seat still takes mail and still has its team tools.
    rig.wait_idle_and_deliver("after the refusal");
    wait_for_or_panic("the team tool result", || rig.log().iter().any(|e| e["tool"]["result"]["isError"] == false), Duration::from_secs(15));
    let inbox = rig.ta(&["inbox", "leader", "--json"]).json();
    assert!(inbox["messages"].as_array().unwrap().iter().any(|m| m["sender"] == SEAT && m["content"] == "team tool works"), "{inbox}");
}

#[test]
fn a_bypass_seat_confirms_each_request_once() {
    let ask = json!({"permission": [{"optionId": "always", "kind": "allow_always"}, {"optionId": "yes", "kind": "allow_once"}, {"optionId": "no", "kind": "reject_once"}]});
    let rig = Rig::new("m52-g-bypass", json!({"turns": [[ask, ask, chunk()]]}));
    rig.start("true");
    rig.deliver("needs confirmation twice");
    assert_eq!(answers(&rig, 2), ["yes", "yes"]);
}

#[test]
fn a_roster_seat_carries_only_its_own_effort_and_must_name_a_model() {
    let rig = Rig::new("m52-g-roster", json!({}));
    let agents = rig.ws.path().join("roles/agents");
    fs::create_dir_all(&agents).unwrap();
    fs::write(rig.ws.path().join("roles/TEAM.md"), "---\nname: current\nobjective: bounded\nprovider_effort: high\n---\nTeam.\n").unwrap();
    let role = |extra: &str| fs::write(agents.join(format!("{SEAT}.md")),
        format!("---\nname: {SEAT}\nrole: worker\nprovider: {ID}\n{extra}auth_mode: subscription\n---\n{ROLE}\n")).unwrap();
    role("");
    let out = rig.ta(&["start", "--from", "roles", "--json"]);
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(!out.is_success() && text.contains("model"), "the refusal names the missing model: {text}");
    assert_eq!(rig.wrapped().len(), 0, "grok ran without a chosen model");
    role("model: m1\n");
    let out = rig.ta(&["start", "--from", "roles", "--json"]);
    assert!(out.is_success(), "{} {}", out.stdout, out.stderr);
    let argv = rig.launches()[0]["argv"].clone();
    assert!(!argv.as_array().unwrap().contains(&json!("--reasoning-effort")), "team effort leaked: {argv}");
}

#[test]
fn an_explicit_effort_reaches_the_agent() {
    let rig = Rig::new("m52-g-effort", json!({}));
    let out = rig.ta(&["start", SEAT, "--provider", ID, "--model", "m1", "--effort", "high", "--bypass", "true", "--json"]);
    assert!(out.is_success(), "{} {}", out.stdout, out.stderr);
    assert_eq!(rig.launches()[0]["argv"],
        json!(["agent", "--no-leader", "-m", "m1", "--reasoning-effort", "high", "--always-approve", "stdio"]));
}

#[test]
fn busy_mail_waits_in_the_inbox_and_drains_one_at_a_time_in_order() {
    let rig = Rig::new("m52-g-busy", json!({"turns": [[chunk(), {"wait": "go"}], [chunk()]]}));
    rig.start("true");
    rig.deliver("first");
    for text in ["second", "third"] {
        let receipt = assert_stored_not_delivered(&rig.ws, &rig.send(text, &[]));
        assert_eq!(receipt["route"], ID, "{receipt}");
        assert!(receipt["delivery_error"].as_str().unwrap().starts_with("grok_acp: busy"), "{receipt}");
    }
    let prompts = rig.prompts();
    assert_eq!(prompts.len(), 1, "a second prompt entered a running turn: {prompts:?}");
    assert!(prompts[0].contains("first") && !prompts[0].contains(ROLE), "mail carries mail only: {prompts:?}");
    rig.go("go");
    let prompts = rig.wait_prompts(3);
    assert!(prompts[1].contains("second") && prompts[2].contains("third"), "{prompts:?}");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.prompts().len(), 3, "a mail was submitted twice");
    assert!(!rig.log().iter().any(|e| e.get("overlap").is_some()), "prompts overlapped");
}

#[test]
fn late_evidence_upgrades_the_same_mail_without_resubmitting() {
    let replay = json!({"replay": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old"}}});
    let unnamed = json!({"notify": {"method": "_x.ai/queue/changed", "params": {"runningPromptId": null}}});
    let rig = Rig::new("m52-g-late", json!({"turns": [[replay, unnamed, {"wait": "go"}, chunk()]]}));
    rig.start("true");
    let first = rig.send("slow", &[]).json();
    assert_eq!((&first["submission"], &first["live"]), (&json!("uncertain"), &json!(false)), "{first}");
    let id = first["message_id"].as_str().unwrap();
    let again = rig.send("slow", &["--message-id", id]).json();
    assert_eq!((&again["submission"], &again["duplicate"]), (&json!("uncertain"), &json!(true)), "{again}");
    rig.go("go");
    wait_for_or_panic("the same record becomes accepted", || {
        let receipt = rig.send("slow", &["--message-id", id]).json();
        receipt["message_id"] == id && receipt["submission"] == "accepted"
    }, Duration::from_secs(15));
    assert_eq!(rig.prompts().len(), 1, "an uncertain mail was submitted again");
}

#[test]
fn the_vendor_queue_receipt_is_acceptance_before_any_output() {
    let queued = json!({"notify": {"method": "_x.ai/queue/changed", "params": {"runningPromptId": "p-1"}}});
    let rig = Rig::new("m52-g-queue", json!({"turns": [[queued, {"wait": "never"}]]}));
    rig.start("true");
    rig.deliver("queued");
}

#[test]
fn stop_closes_the_connection_and_leaves_nothing_running() {
    let rig = Rig::new("m52-g-stop", json!({}));
    rig.start("true");
    rig.deliver("before stop");
    let pane = rig.endpoint();
    assert!(pane.is_some());
    let out = rig.ta(&["stop", SEAT, "--json"]);
    assert!(out.is_success(), "{} {}", out.stdout, out.stderr);
    assert!(rig.log().iter().any(|e| e["exit"] == 0), "the worker ends on closed input, not on a signal");
    rig.assert_nothing_runs(pane);
    assert_stored_not_delivered(&rig.ws, &rig.send("after stop", &[]));
    assert_eq!(rig.prompts().len(), 1);
}

#[test]
fn stop_signals_a_worker_that_ignores_closed_input() {
    let rig = Rig::new("m52-g-stuck", json!({"ignore_eof": true}));
    rig.start("true");
    let pane = rig.endpoint();
    let out = rig.ta(&["stop", SEAT, "--json"]);
    assert!(out.is_success(), "{} {}", out.stdout, out.stderr);
    rig.assert_nothing_runs(pane);
}

#[test]
fn a_preserved_restart_loads_the_same_session_and_leaves_waiting_mail_alone() {
    let rig = Rig::new("m52-g-resume", json!({"turns": [[chunk(), {"wait": "never"}]]}));
    rig.start("true");
    rig.deliver("before restart");
    assert_stored_not_delivered(&rig.ws, &rig.send("waiting", &[]));
    let session = rig.requests("session/prompt")[0]["sessionId"].clone();
    rig.script(&json!({"version": VERSION}));

    let out = rig.ta(&["restart", SEAT, "--session", "preserve", "--json"]);
    assert!(out.is_success(), "{} {}", out.stdout, out.stderr);
    assert_eq!(rig.requests("session/new").len(), 1, "a preserved restart opened a new session");
    let loads = rig.requests("session/load");
    assert_eq!(loads.len(), 1, "{loads:?}");
    assert_eq!(loads[0]["sessionId"], session);
    assert_eq!(loads[0]["mcpServers"][0]["name"], "team_orchestrator");
    assert!(loads[0]["_meta"]["rules"].as_str().is_some_and(|rules| rules.contains(ROLE)), "{}", loads[0]);

    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(rig.prompts().len(), 1, "waiting mail was submitted by the restart itself");
    rig.deliver("sent after the restart");
    let prompts = rig.prompts();
    assert!(prompts.len() == 2 && prompts[1].contains("sent after the restart"), "{prompts:?}");
    assert_eq!(rig.requests("session/prompt")[1]["sessionId"], session);
}

#[test]
fn a_preserved_restart_never_falls_back_to_a_new_session() {
    let rig = Rig::new("m52-g-noload", json!({}));
    rig.start("true");
    rig.deliver("before restart");
    rig.script(&json!({"version": VERSION, "load": false}));
    let out = rig.ta(&["restart", SEAT, "--session", "preserve", "--json"]);
    assert!(!out.is_success(), "{} {}", out.stdout, out.stderr);
    assert_eq!(rig.requests("session/new").len(), 1, "history was dropped silently");
    assert_eq!(rig.prompts().len(), 1);
    rig.assert_no_terminal_ui();
    rig.assert_nothing_runs(None);
}

#[test]
fn a_missing_command_is_refused_by_name() {
    let rig = Rig::new("m52-g-missing", json!({}));
    fs::remove_file(rig.wrapper.join("grok")).unwrap();
    fs::remove_file(rig.peer.join("grok")).unwrap();
    let text = rig.assert_refused_for_cause(&rig.try_start("true"));
    assert!(text.replace(ID, "").contains("grok"), "the refusal names the missing command: {text}");
}

#[test]
fn an_unrecognised_version_is_refused_before_the_agent_runs() {
    let rig = Rig::new("m52-g-version", json!({"version": "2026.12.23-045d656"}));
    let text = rig.assert_refused_for_cause(&rig.try_start("true"));
    assert!(text.to_lowercase().contains("version"), "the refusal names the version: {text}");
    assert_eq!(rig.launches(), Vec::<Value>::new());
}

// The next two reach the agent, so only the shared startup path can word their reason; what is
// checked here is the refusal, no mail, no terminal UI and no residue.
#[test]
fn a_session_on_another_model_is_refused() {
    let rig = Rig::new("m52-g-model", json!({"model": "m2"}));
    rig.assert_start_refused(&rig.try_start("true"));
    assert_eq!(rig.requests("session/new").len(), 1);
}

#[test]
fn a_session_that_needs_a_login_is_refused_without_logging_in() {
    let rig = Rig::new("m52-g-login", json!({"login": true}));
    rig.assert_start_refused(&rig.try_start("true"));
    assert_eq!(rig.requests("session/new").len(), 1);
    assert_eq!(rig.requests("authenticate"), Vec::<Value>::new());
}
