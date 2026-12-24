//! M52 · the `cursor_acp` worker through the public command
//! (backend:host-contract/cursor-acp-worker, backend:terminal/structured-channel,
//! backend:terminal/acp-dialect).
//!
//! A scripted `cursor-agent` is installed the way the legacy CLI is: a version directory holding the
//! launcher, its bundled `node` and `index.js`, linked from PATH behind a user's own wrapper. It runs
//! the shared ACP peer, so nothing here reaches a network, an account or a model.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "e2e/framework.rs"]
pub mod framework;
use framework::{run_ta_env, state_agent, state_has_agent, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const ID: &str = "cursor_acp";
const SEAT: &str = "m52-seat";
const LEGACY: &str = "2026.12.23-045d656";
const UNIFIED: &str = "grok 2.0.25 (d45bc0d81417, public 1.0.116) [unified]";
const ROLE: &str = "M52-ROLE-DUTIES";
const PEER: &str = include_str!("fixtures/m52/fake_acp.py");

/// Follows links to its own directory, then runs the bundled engine, like the vendor launcher.
const LAUNCHER: &str = r#"#!/bin/bash
self="$0"
while [ -L "$self" ]; do self="$(readlink "$self")"; done
here="$(cd "$(dirname "$self")" && pwd)"
exec -a "$0" "$here/node" "$here/index.js" "$@"
"#;

/// The engine stays the provider process: it owns stdin's lifetime and reports how it was ended.
const ENGINE: &str = r#"here="$(cd "$(dirname "$0")" && pwd)"
[ "$*" = "--version" ] && { "@PYTHON@" "$here/peer.py" --version; exit; }
[ "${!#}" = "acp" ] || { echo "$*" >> "$here/refused.log"; exit 64; }
echo $$ >> "$here/native.pid"
exec 3<&0
"@PYTHON@" "$here/peer.py" "$@" <&3 &
child=$!
exec 3<&- </dev/null
trap 'echo TERM >> "$here/native.signal"; kill -9 $child; trap - TERM; kill -TERM $$' TERM
wait $child
"#;

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path).unwrap_or_default().lines().map(Into::into).collect()
}

struct Cursor {
    ws: TestWorkspace,
    /// The version directory; the peer keeps its script and log here.
    install: PathBuf,
    bin: PathBuf,
    path: String,
}

impl Cursor {
    fn new(tag: &str, script: Value) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let bin = ws.path().join("user-bin");
        let public = ws.path().join("public-bin");
        let install = ws.path().join("versions").join(LEGACY);
        for dir in [&bin, &public, &install] {
            fs::create_dir_all(dir).unwrap();
        }
        let python = Command::new("python3").args(["-c", "import sys; print(sys.executable)"]).output().unwrap();
        let python = String::from_utf8(python.stdout).unwrap();
        executable(&install.join("cursor-agent"), LAUNCHER);
        fs::copy("/bin/bash", install.join("node")).unwrap();
        fs::write(install.join("index.js"), ENGINE.replace("@PYTHON@", python.trim())).unwrap();
        fs::write(install.join("peer.py"), PEER).unwrap();
        symlink(install.join("cursor-agent"), public.join("cursor-agent")).unwrap();

        let ambient = std::env::var_os("PATH").unwrap_or_default();
        let tmux = std::env::split_paths(&ambient).map(|d| d.join("tmux")).find(|p| p.is_file()).expect("tmux on PATH");
        let record = |name: &str, next: &Path| format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n", bin.join(name).display(), next.display());
        executable(&bin.join("cursor-agent"), &record("cursor.log", &public.join("cursor-agent")));
        executable(&bin.join("tmux"), &record("tmux.log", &tmux));
        let path = std::env::join_paths([bin.clone(), public].into_iter().chain(std::env::split_paths(&ambient))).unwrap();
        let this = Self { ws, install, bin, path: path.into_string().unwrap() };
        this.script(script);
        this
    }

    /// Legacy version unless the script names another; read again by the peer at every prompt.
    fn script(&self, mut script: Value) {
        if script["version"].is_null() {
            script["version"] = json!(LEGACY);
        }
        fs::write(self.install.join("acp.json"), script.to_string()).unwrap();
    }

    fn run(&self, args: &[&str]) -> TaResult {
        run_ta_env(&self.ws, args, &[
            ("PATH", &self.path),
            ("CURSOR_API_KEY", "m52-placeholder"),
            ("CURSOR_API_ENDPOINT", "http://127.0.0.1:1"),
        ])
    }

    fn start(&self, extra: &[&str]) -> TaResult {
        let mut args = vec!["start", SEAT, "--provider", ID, "--model", "m1", "--role", ROLE, "--json"];
        if !extra.contains(&"--bypass") {
            args.extend(["--bypass", "false"]);
        }
        args.extend(extra);
        let out = self.run(&args);
        if let Some(socket) = self.ws.state_json_path().exists()
            .then(|| self.ws.read_state()["tmux_socket"].as_str().map(PathBuf::from)).flatten().filter(|s| s.exists())
        {
            self.ws.register_owned_tmux_socket(&socket);
        }
        out
    }

    #[track_caller]
    fn started(&self, extra: &[&str]) {
        let out = self.start(extra);
        assert!(out.is_success(), "start failed: {}{}", out.stdout, out.stderr);
    }

    fn send(&self, id: &str, text: &str) -> Value {
        self.run(&["send", SEAT, text, "--message-id", id, "--detail", "--json"]).json()
    }

    fn log(&self) -> Vec<Value> {
        lines(&self.install.join("acp.log")).iter().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    /// Provider processes started for work, as opposed to version queries.
    fn sessions(&self) -> Vec<Value> {
        self.log().into_iter().filter(|e| e["argv"].is_array() && e["argv"] != json!(["--version"])).collect()
    }

    fn frames(&self, method: &str) -> Vec<Value> {
        self.log().into_iter().map(|e| e["in"].clone()).filter(|f| f["method"] == method).collect()
    }

    fn prompts(&self) -> Vec<String> {
        self.frames("session/prompt").iter().map(|f| f["params"]["prompt"].as_array().unwrap().iter()
            .filter_map(|block| block["text"].as_str()).collect()).collect()
    }

    fn release(&self, name: &str) {
        fs::write(self.install.join(name), "").unwrap();
    }

    /// Every process this installation started that is still there.
    fn alive(&self) -> Vec<u32> {
        let logged = self.log().into_iter().filter_map(|e| e["pid"].as_u64()).map(|p| p as u32);
        let native = lines(&self.install.join("native.pid")).into_iter().filter_map(|p| p.parse().ok());
        let mut pids: Vec<u32> = logged.chain(native).collect();
        pids.sort_unstable();
        pids.dedup();
        pids.retain(|pid| Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(LEGACY)));
        pids
    }

    fn tmux(&self) -> String {
        fs::read_to_string(self.bin.join("tmux.log")).unwrap_or_default()
    }

    #[track_caller]
    fn never_typed(&self) {
        let tmux = self.tmux();
        for verb in ["send-keys", "paste-buffer", "load-buffer", "set-buffer"] {
            assert!(!tmux.contains(verb), "a structured seat never types into its pane: {tmux}");
        }
        assert_eq!(lines(&self.install.join("refused.log")), Vec::<String>::new(), "only the ACP service is started");
    }

    /// Refused before a pane, a provider session or a seat file existed.
    #[track_caller]
    fn untouched(&self, out: &TaResult) -> String {
        let text = format!("{}{}", out.stdout, out.stderr);
        assert!(!out.is_success(), "must be refused: {text}");
        let tmux = self.tmux();
        for verb in ["new-session", "new-window", "split-window", "respawn"] {
            assert!(!tmux.contains(verb), "a pane was created before the refusal: {tmux}");
        }
        assert_eq!(self.sessions(), Vec::<Value>::new(), "no provider session was started");
        assert_eq!(seat_files(&self.ws.path().join(".team")), Vec::<PathBuf>::new(), "seat files were written");
        if self.ws.state_json_path().exists() {
            assert!(!state_has_agent(&self.ws.read_state(), SEAT), "{}", self.ws.read_state());
        }
        text
    }

    /// A start that got as far as the provider and failed there leaves nothing running or claimed.
    #[track_caller]
    fn failed_start(&self) -> String {
        let out = self.start(&[]);
        let text = format!("{}{}", out.stdout, out.stderr);
        assert!(!out.is_success(), "must fail: {text}");
        assert_eq!(self.sessions().len(), 1, "one ACP attempt and no second way in: {text}");
        assert_eq!(self.prompts(), Vec::<String>::new(), "no business message was sent");
        self.never_typed();
        wait_for_or_panic("the failed provider to exit", || self.alive().is_empty(), Duration::from_secs(15));
        if self.ws.state_json_path().exists() {
            let state = self.ws.read_state();
            assert!(!state_has_agent(&state, SEAT) || state_agent(&state, SEAT)["status"] != "running", "{state}");
        }
        text
    }
}

impl Drop for Cursor {
    fn drop(&mut self) {
        for pid in self.alive() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

fn seat_files(at: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(at) else { return Vec::new() };
    entries.flat_map(|entry| {
        let path = entry.unwrap().path();
        let mut found = if path.is_dir() { seat_files(&path) } else { Vec::new() };
        // An empty command lock claims nothing and outlives every refused command.
        if path.file_name().unwrap().to_string_lossy().contains(SEAT) && path.extension().is_none_or(|e| e != "lock") {
            found.push(path);
        }
        found
    }).collect()
}

fn reply() -> Value {
    json!({"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}})
}

#[track_caller]
fn accepted(receipt: &Value) {
    assert_eq!(receipt["submission"], "accepted", "{receipt}");
    assert!(receipt["delivery_error"].is_null(), "{receipt}");
}

// ---- start and delivery

#[test]
fn a_start_goes_through_the_users_command_and_delivers_over_acp() {
    let cursor = Cursor::new("m52-cur-start", json!({}));
    cursor.started(&[]);

    let sessions = cursor.sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["argv"], json!(["--model", "m1", "acp"]));
    let through_wrapper = lines(&cursor.bin.join("cursor.log"));
    assert!(through_wrapper.iter().any(|line| line == "--model m1 acp"), "the user's wrapper runs: {through_wrapper:?}");
    for key in ["CURSOR_API_KEY", "CURSOR_API_ENDPOINT"] {
        assert!(!sessions[0]["env_keys"].as_array().unwrap().contains(&json!(key)), "{key} reached the provider");
    }

    assert_eq!(cursor.frames("initialize").len(), 1);
    let opened = cursor.frames("session/new");
    assert_eq!(opened.len(), 1, "{opened:?}");
    let project = cursor.ws.path().canonicalize().unwrap();
    assert_eq!(Path::new(opened[0]["params"]["cwd"].as_str().unwrap()).canonicalize().unwrap(), project);
    assert_eq!(opened[0]["params"]["mcpServers"].as_array().unwrap().len(), 1, "the team tools: {}", opened[0]);
    assert_eq!(cursor.frames("authenticate"), Vec::<Value>::new(), "never logs in for the user");
    assert_eq!(cursor.frames("session/load"), Vec::<Value>::new());
    assert_eq!(cursor.prompts(), Vec::<String>::new(), "starting is not a prompt");
    assert!(!project.join(".cursor").exists(), "no project Cursor configuration is written");
    let state = cursor.ws.read_state();
    assert_eq!(state_agent(&state, SEAT)["provider"], ID, "{state}");

    let first = cursor.send("m52-first", "first message");
    accepted(&first);
    assert_eq!(first["route"], ID, "{first}");
    accepted(&cursor.send("m52-second", "second message"));
    let prompts = cursor.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let role = prompts[0].find(ROLE).expect("the first prompt carries the role");
    assert!(role < prompts[0].find("first message").expect("and then the message"), "{prompts:?}");
    assert_eq!(prompts[0].matches(ROLE).count(), 1, "{prompts:?}");
    assert!(prompts[1].contains("second message") && !prompts[1].contains(ROLE), "the role is not repeated: {prompts:?}");
    cursor.never_typed();
}

#[test]
fn a_teammates_team_tools_work_from_inside_its_turn() {
    let call = json!({"tool": {"name": "send_message", "arguments": {"to": "leader", "content": "m52 hello leader"}}});
    let cursor = Cursor::new("m52-cur-tool", json!({"turns": [[call, reply(), {"stop": "end_turn"}]]}));
    cursor.started(&[]);
    accepted(&cursor.send("m52-tool", "say hello"));
    wait_for_or_panic("the tool result", || cursor.log().iter().any(|e| !e["tool"].is_null()), Duration::from_secs(20));
    let inbox = cursor.run(&["inbox", "leader", "-n", "5", "--json"]);
    assert!(inbox.stdout.contains("m52 hello leader"), "{}{}", inbox.stdout, inbox.stderr);
    assert!(inbox.stdout.contains(SEAT), "sent as the seat itself: {}", inbox.stdout);
}

#[test]
fn permission_requests_follow_the_roles_bypass_setting() {
    let options = json!([
        {"optionId": "always", "name": "Always", "kind": "allow_always"},
        {"optionId": "once", "name": "Once", "kind": "allow_once"},
        {"optionId": "no", "name": "No", "kind": "reject_once"},
    ]);
    for (bypass, argv, option) in [
        ("false", json!(["--model", "m1", "acp"]), "no"),
        ("true", json!(["--model", "m1", "--force", "acp"]), "once"),
    ] {
        let cursor = Cursor::new("m52-cur-perm", json!({"turns": [[{"permission": options}, {"stop": "end_turn"}]]}));
        cursor.started(&["--bypass", bypass]);
        assert_eq!(cursor.sessions()[0]["argv"], argv);
        accepted(&cursor.send("m52-perm", "needs permission"));
        let answers = || cursor.log().into_iter().map(|e| e["in"]["result"]["outcome"].clone())
            .filter(|o| !o.is_null()).collect::<Vec<_>>();
        wait_for_or_panic("the permission answer", || !answers().is_empty(), Duration::from_secs(10));
        assert_eq!(answers(), [json!({"outcome": "selected", "optionId": option})], "bypass {bypass}");
    }
}

// ---- busy and late evidence

#[test]
fn messages_sent_during_a_turn_wait_and_are_submitted_once_in_order() {
    let done = json!({"stop": "end_turn"});
    let cursor = Cursor::new("m52-cur-busy", json!({"turns": [[reply(), {"wait": "go"}, done], [reply(), done]]}));
    cursor.started(&[]);
    accepted(&cursor.send("m52-a", "message a"));
    for (id, text) in [("m52-b", "message b"), ("m52-c", "message c")] {
        let receipt = cursor.send(id, text);
        assert_eq!(receipt["stored"], true, "{receipt}");
        assert_eq!(receipt["submission"], "not_attempted", "{receipt}");
        assert_eq!(receipt["delivery_error"], format!("{ID}: busy"), "{receipt}");
    }
    assert_eq!(cursor.prompts().len(), 1, "nothing is submitted into a running turn");

    cursor.release("go");
    wait_for_or_panic("the waiting messages", || cursor.prompts().len() >= 3, Duration::from_secs(20));
    for (id, text) in [("m52-b", "message b"), ("m52-c", "message c")] {
        wait_for_or_panic(id, || cursor.send(id, text)["submission"] == "accepted", Duration::from_secs(20));
    }
    let prompts = cursor.prompts();
    assert_eq!(prompts.len(), 3, "each message is submitted once: {prompts:?}");
    for (prompt, text) in prompts.iter().zip(["message a", "message b", "message c"]) {
        assert!(prompt.contains(text), "{prompts:?}");
    }
    assert!(cursor.log().iter().all(|e| e["overlap"].is_null()), "one prompt at a time");
    cursor.never_typed();
}

#[test]
fn an_unconfirmed_message_is_uncertain_until_late_evidence_and_never_repeated() {
    let cursor = Cursor::new("m52-cur-late", json!({"turns": [[{"wait": "go"}, reply(), {"stop": "end_turn"}]]}));
    cursor.started(&[]);
    let receipt = cursor.send("m52-late", "quiet message");
    assert_eq!(receipt["submission"], "uncertain", "written, but nothing came back: {receipt}");
    assert_ne!(receipt["retry_allowed"], true, "{receipt}");
    assert_eq!(cursor.prompts().len(), 1);

    cursor.release("go");
    wait_for_or_panic("the same record to be upgraded",
        || cursor.send("m52-late", "quiet message")["submission"] == "accepted", Duration::from_secs(20));
    assert_eq!(cursor.prompts().len(), 1, "the message was submitted once");
    cursor.never_typed();
}

// ---- refusals before any effect

#[test]
fn a_unified_grok_build_is_refused_and_points_to_grok_acp() {
    let cursor = Cursor::new("m52-cur-unified", json!({"version": UNIFIED}));
    let out = cursor.start(&[]);
    let text = cursor.untouched(&out);
    assert!(text.contains(ID) && text.contains("grok_acp"), "names what was asked and what to use: {text}");
    for part in ["user-bin", "public-bin", LEGACY] {
        assert!(!text.contains(part), "no installation path: {text}");
    }
}

#[test]
fn an_unrecognised_version_is_refused_before_any_effect() {
    let cursor = Cursor::new("m52-cur-unknown", json!({"version": "cursor-agent next"}));
    let out = cursor.start(&[]);
    let text = cursor.untouched(&out);
    assert!(text.contains(ID), "{text}");
    assert!(cursor.log().iter().any(|e| e["argv"] == json!(["--version"])), "the version was asked first: {text}");
}

#[test]
fn an_explicit_effort_is_refused_before_any_effect() {
    let cursor = Cursor::new("m52-cur-effort", json!({}));
    let out = cursor.start(&["--effort", "high"]);
    let text = cursor.untouched(&out);
    assert!(text.to_lowercase().contains("effort"), "{text}");
}

// ---- failures after the provider answered

#[test]
fn a_provider_that_needs_login_fails_the_start_without_falling_back() {
    let cursor = Cursor::new("m52-cur-login", json!({"login": true}));
    cursor.failed_start();
    assert_eq!(cursor.frames("authenticate"), Vec::<Value>::new(), "never logs in for the user");
}

#[test]
fn a_failed_login_start_passes_on_the_providers_own_words() {
    let cursor = Cursor::new("m52-cur-words", json!({"login": true}));
    let text = cursor.failed_start();
    assert!(text.contains("Authentication required"), "the user learns that a login is needed: {text}");
}

#[test]
fn a_reported_model_must_be_the_roles_model_and_may_be_absent() {
    let cursor = Cursor::new("m52-cur-model", json!({"model": "another-model"}));
    cursor.failed_start();

    let cursor = Cursor::new("m52-cur-nomodel", json!({"model": null}));
    cursor.started(&[]);
    accepted(&cursor.send("m52-nomodel", "hello"));
}

// ---- restart and stop

#[test]
fn a_restart_loads_the_same_session_without_repeating_the_role() {
    let cursor = Cursor::new("m52-cur-restart", json!({}));
    cursor.started(&[]);
    accepted(&cursor.send("m52-before", "before restart"));
    let session = cursor.frames("session/prompt")[0]["params"]["sessionId"].clone();
    // From here a prompt gives no evidence, so only replayed history could fake an acceptance.
    cursor.script(json!({"turns": [[{"replay": reply()["update"]}, {"wait": "go"}, reply(), {"stop": "end_turn"}]]}));

    let out = cursor.run(&["restart", SEAT, "--session", "preserve", "--json"]);
    assert!(out.is_success(), "{}{}", out.stdout, out.stderr);
    let sessions = cursor.sessions();
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert_ne!(sessions[0]["pid"], sessions[1]["pid"], "a new provider process");
    let loaded = cursor.frames("session/load");
    assert_eq!(loaded.len(), 1, "{loaded:?}");
    assert_eq!(loaded[0]["params"]["sessionId"], session);
    assert_eq!(cursor.frames("session/new").len(), 1, "no fresh session was opened instead");
    assert_eq!(cursor.prompts().len(), 1, "restarting is not a prompt");

    let receipt = cursor.send("m52-after", "after restart");
    assert_eq!(receipt["submission"], "uncertain", "replayed history is not evidence: {receipt}");
    cursor.release("go");
    wait_for_or_panic("the live reply", || cursor.send("m52-after", "after restart")["submission"] == "accepted",
        Duration::from_secs(20));
    let prompts = cursor.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(prompts[1].contains("after restart") && !prompts[1].contains(ROLE), "{prompts:?}");
    assert_eq!(cursor.frames("session/prompt")[1]["params"]["sessionId"], session);
}

#[test]
fn a_stop_closes_input_first_and_terminates_only_a_provider_that_ignores_it() {
    for ignores in [false, true] {
        let cursor = Cursor::new("m52-cur-stop", json!({"ignore_eof": ignores}));
        cursor.started(&[]);
        assert!(!cursor.alive().is_empty(), "the provider runs");
        let begun = Instant::now();
        let out = cursor.run(&["stop", SEAT, "--json"]);
        assert!(out.is_success(), "ignores {ignores}: {}{}", out.stdout, out.stderr);
        assert!(begun.elapsed() < Duration::from_secs(30), "stop is bounded: {:?}", begun.elapsed());
        assert_eq!(cursor.alive(), Vec::<u32>::new(), "ignores {ignores}: a stopped seat leaves no provider process");
        let signals = lines(&cursor.install.join("native.signal"));
        let exits = cursor.log().iter().filter(|e| e["exit"] == 0).count();
        assert_eq!((signals.len(), exits), if ignores { (1, 0) } else { (0, 1) }, "ignores {ignores}: {signals:?}");
        let state = cursor.ws.read_state();
        assert_ne!(state_agent(&state, SEAT)["status"], "running", "{state}");
        cursor.never_typed();
    }
}
