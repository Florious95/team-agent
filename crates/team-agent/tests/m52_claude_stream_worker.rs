//! M52 · backend:host-contract/claude-stream-worker through the public command, with the delivery and
//! channel rules it shares (backend:delivery/structured-inbox-wakeup, backend:terminal/structured-channel).
//!
//! `claude` on PATH is a user wrapper in front of a native image, here a real Python running a
//! scripted peer. No model, network or credential. Exact-name routing and roster admission are in
//! `m52_structured_relay_seam.rs`; the conversation itself is in the contract crate's
//! `m52_claude_stream_contract.rs`.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "e2e/framework.rs"]
pub mod framework;
use framework::{hermetic_guard, run_ta_env, state_has_agent, ta_binary, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, time::Duration};

const ID: &str = "claude_stream";
const SOON: Duration = Duration::from_secs(10);
/// The path of the image that really runs: macOS `python3` re-executes itself from a framework.
const IMAGE: &str = "import ctypes, os, sys
if sys.platform == 'darwin':
    path = ctypes.create_string_buffer(4096)
    ctypes.CDLL(None).proc_pidpath(os.getpid(), path, 4096)
    print(path.value.decode())
else:
    print(os.path.realpath('/proc/self/exe'))";

fn everything(out: &TaResult) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

fn alive(pid: u64) -> bool {
    let out = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// The value after an option.
fn value<'a>(start: &'a Value, option: &str) -> Option<&'a str> {
    let argv = start["argv"].as_array().unwrap();
    let at = argv.iter().position(|arg| arg == option)?;
    argv.get(at + 1).and_then(Value::as_str)
}

/// A turn that is accepted at once and then runs until the file `until` appears.
fn long_turn(until: &str) -> Value {
    json!([{"lifecycle": "queued"}, {"lifecycle": "started"}, {"init": {}}, {"replay": true}, {"wait": until},
        {"text": "ok"}, {"result": {}}, {"lifecycle": "completed"}])
}

fn quick_turn() -> Value {
    json!([{"lifecycle": "queued"}, {"lifecycle": "started"}, {"init": {}}, {"replay": true}, {"text": "ok"},
        {"result": {}}, {"lifecycle": "completed"}])
}

struct Lab {
    ws: TestWorkspace,
    bin: PathBuf,
    path: String,
}

impl Lab {
    fn new(tag: &str, script: Value) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let bin = ws.caller.as_ref().unwrap().root().join("m52-claude");
        let (wrapper, native) = (bin.join("wrapper"), bin.join("native"));
        fs::create_dir_all(&wrapper).unwrap();
        fs::create_dir_all(&native).unwrap();
        for (name, text) in [("fake_acp.py", include_str!("fixtures/m52/fake_acp.py")),
            ("fake_claude_stream.py", include_str!("fixtures/m52/fake_claude_stream.py"))] {
            fs::write(bin.join(name), text).unwrap();
        }
        let image = Command::new("python3").args(["-I", "-c", IMAGE]).output().expect("python3");
        let image = String::from_utf8(image.stdout).unwrap();
        std::os::unix::fs::symlink(image.trim(), native.join("claude")).unwrap();
        let body = format!("#!/bin/sh\necho $$ >> '{0}/wrapper.log'\nexec '{0}/native/claude' -I '{0}/fake_claude_stream.py' \"$@\"\n", bin.display());
        fs::write(wrapper.join("claude"), body).unwrap();
        fs::set_permissions(wrapper.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        // No other Claude is reachable, so a missing command stays missing.
        let ambient = std::env::var_os("PATH").unwrap();
        let rest = std::env::split_paths(&ambient).filter(|dir| !dir.join("claude").exists());
        let path = std::env::join_paths([wrapper, native].into_iter().chain(rest)).unwrap().into_string().unwrap();
        let lab = Self { ws, bin, path };
        lab.script(script);
        lab
    }

    fn started(tag: &str, script: Value) -> Self {
        let lab = Self::new(tag, script);
        lab.ok(&lab.start_args());
        lab.wait_tools(1);
        lab
    }

    /// The team tools of the `count`th seat process are connected: it can take mail.
    #[track_caller]
    fn wait_tools(&self, count: usize) {
        wait_for_or_panic("connected team tools", || self.log().iter().filter(|e| e["tools"].is_array()).count() >= count, SOON);
    }

    fn start_args(&self) -> [&'static str; 9] {
        ["start", "worker", "--provider", ID, "--model", "m1", "--bypass", "false", "--json"]
    }

    fn script(&self, script: Value) {
        fs::write(self.bin.join("claude.json"), script.to_string()).unwrap();
    }

    /// Let a scripted turn pass its `{"wait": name}` step.
    fn release(&self, name: &str) {
        fs::write(self.bin.join(name), "").unwrap();
    }

    fn run_with(&self, args: &[&str], extra: &[(&str, &str)]) -> TaResult {
        let env = [&[("PATH", self.path.as_str())], extra].concat();
        let out = run_ta_env(&self.ws, args, &env);
        if self.ws.state_json_path().exists() {
            let state = self.ws.read_state();
            if let Some(socket) = state["tmux_socket"].as_str().filter(|path| Path::new(path).exists()) {
                self.ws.register_owned_tmux_socket(Path::new(socket));
            }
        }
        out
    }

    fn run(&self, args: &[&str]) -> TaResult {
        self.run_with(args, &[])
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(out.is_success(), "{args:?}: {}\n{:?}", everything(&out), self.log());
        let receipt = out.json();
        assert_ne!(receipt["ok"], false, "{args:?}: {receipt}");
        receipt
    }

    /// Send and return the full receipt, whatever became of the message.
    #[track_caller]
    fn send(&self, text: &str) -> Value {
        self.send_as(text, &[])
    }

    #[track_caller]
    fn send_as(&self, text: &str, extra: &[&str]) -> Value {
        let out = self.run(&[&["send", "worker", text, "--detail", "--json"], extra].concat());
        let receipt = out.json();
        assert_eq!((&receipt["stored"], &receipt["route"]), (&json!(true), &json!(ID)), "{}", everything(&out));
        receipt
    }

    fn log(&self) -> Vec<Value> {
        let text = fs::read_to_string(self.bin.join("claude.log")).unwrap_or_default();
        text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    fn starts(&self) -> Vec<Value> {
        self.log().into_iter().filter(|entry| entry["argv"].is_array()).collect()
    }

    /// Starts of the seat's own process, without version and catalog questions.
    fn seats(&self) -> Vec<Value> {
        self.starts().into_iter().filter(|s| value(s, "--session-id").is_some() || value(s, "--resume").is_some()).collect()
    }

    /// Frames the seat's processes were given, in order.
    fn received(&self) -> Vec<Value> {
        let pids: Vec<Value> = self.seats().iter().map(|s| s["pid"].clone()).collect();
        self.log().into_iter().filter(|e| e["in"].is_object() && pids.contains(&e["pid"])).map(|e| e["in"].clone()).collect()
    }

    /// The business messages, as text.
    fn prompts(&self) -> Vec<String> {
        self.received().iter().filter(|f| f["type"] == "user").map(|f| f["message"]["content"].to_string()).collect()
    }

    #[track_caller]
    fn wait_prompts(&self, count: usize) {
        wait_for_or_panic(&format!("{count} messages at the native process"), || self.prompts().len() >= count, SOON);
    }

    /// `count` turns have ended, and the seat had time to read the last result.
    #[track_caller]
    fn wait_turns(&self, count: usize) {
        wait_for_or_panic(&format!("{count} finished turns"), || self.log().iter().filter(|e| e["done"].is_string()).count() >= count, SOON);
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Each message reached the native process once, alone, with a uuid of its own.
    #[track_caller]
    fn assert_no_repeat(&self) {
        let log = self.log();
        assert!(!log.iter().any(|e| e["overlap"].is_string() || e["duplicate"].is_string()), "{log:?}");
        let mut ids: Vec<String> = self.received().iter().filter(|f| f["type"] == "user").map(|f| f["uuid"].to_string()).collect();
        let all = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), all, "{log:?}");
    }

    fn attach(&self, extra: &[&str]) -> Child {
        let caller = self.ws.caller.as_ref().unwrap();
        let mut command = Command::new(ta_binary());
        caller.configure_command(&mut command);
        self.ws.tmux_root.configure(&mut command);
        command.args(["structured", "attach", "worker", "--team", "current"]).args(extra)
            .current_dir(self.ws.path())
            .env("PATH", hermetic_guard::path_with_test_binary(Some(self.path.clone().into())))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap()
    }

    /// The start or restart failed, no message was given to Claude, no other kind of Claude was
    /// tried instead, and none of its processes is left.
    #[track_caller]
    fn assert_failed_cleanly(&self, out: &TaResult, named: &str) {
        let said = everything(out);
        assert!(!out.is_success(), "{said}");
        assert!(said.contains(named), "the error names {named}: {said}");
        assert!(!said.contains(self.bin.join("native").to_str().unwrap()), "an install path leaked: {said}");
        assert_eq!(self.prompts(), Vec::<String>::new(), "no business message is a probe");
        for start in self.starts() {
            let version = start["argv"] == json!(["--version"]);
            assert!(version || value(&start, "--input-format") == Some("stream-json"), "terminal Claude: {start}");
        }
        wait_for_or_panic("no Claude process is left", || !self.seats().iter().any(|s| alive(s["pid"].as_u64().unwrap())), SOON);
    }
}

#[track_caller]
fn assert_accepted(receipt: &Value) {
    for (field, expected) in [("route", json!(ID)), ("submission", json!("accepted")), ("disposition", json!("started")),
        ("live", json!(true)), ("accepted", json!(true))] {
        assert_eq!(receipt[field], expected, "{field}: {receipt}");
    }
}

#[track_caller]
fn assert_busy(receipt: &Value) {
    assert_eq!((&receipt["live"], &receipt["submission"]), (&json!(false), &json!("not_attempted")), "{receipt}");
    assert!(receipt["delivery_error"].as_str().is_some_and(|e| e.starts_with("claude_stream: busy")), "{receipt}");
}

// ---- start

#[test]
fn a_start_goes_through_the_users_wrapper_and_opens_the_conversation_without_a_message() {
    let lab = Lab::new("m52-start", json!({}));
    let ambient = [("CLAUDECODE", "1"), ("ANTHROPIC_API_KEY", "fixture-not-a-key"), ("ANTHROPIC_AUTH_TOKEN", "fixture-not-a-token")];
    let out = lab.run_with(&lab.start_args(), &ambient);
    assert!(out.is_success(), "{}\n{:?}", everything(&out), lab.log());

    let seats = lab.seats();
    assert_eq!(seats.len(), 1, "{seats:?}");
    let seat = &seats[0];
    let wrapped = fs::read_to_string(lab.bin.join("wrapper.log")).unwrap();
    assert!(wrapped.lines().any(|pid| pid == seat["pid"].to_string()), "the wrapper was bypassed: {wrapped}");
    assert_eq!(seat["cwd"], json!(lab.ws.path()), "{seat}");
    for (option, expected) in [("--model", "m1"), ("--permission-mode", "default"), ("--permission-prompt-tool", "stdio"),
        ("--input-format", "stream-json"), ("--output-format", "stream-json")] {
        assert_eq!(value(seat, option), Some(expected), "{seat}");
    }
    for (key, _) in ambient {
        assert!(!seat["env_keys"].as_array().unwrap().contains(&json!(key)), "{key} reached Claude");
    }
    let received = lab.received();
    assert_eq!(received[0]["request"]["subtype"], "initialize", "{received:?}");
    assert_eq!(lab.prompts(), Vec::<String>::new(), "no business message is a probe");
    assert!(alive(seat["pid"].as_u64().unwrap()));
    assert!(state_has_agent(&lab.ws.read_state(), "worker"));
    for root in [lab.ws.path(), lab.ws.caller.as_ref().unwrap().home()] {
        for name in [".claude", ".claude.json", ".mcp.json", "CLAUDE.md"] {
            assert!(!root.join(name).exists(), "the user's {name} was written");
        }
    }
}

#[test]
fn a_role_file_carries_its_prompt_effort_and_bypass() {
    let lab = Lab::new("m52-role", json!({}));
    let agents = lab.ws.path().join("roles/agents");
    fs::create_dir_all(&agents).unwrap();
    fs::write(lab.ws.path().join("roles/TEAM.md"), "---\nname: demo\nobjective: bounded\n---\nTeam.\n").unwrap();
    fs::write(agents.join("worker.md"), format!(
        "---\nname: worker\nrole: worker\nprovider: {ID}\nmodel: m1\neffort: medium\nauth_mode: subscription\ndangerously_skip_permissions: true\n---\nROLE-DUTIES-7.\n",
    )).unwrap();
    lab.ok(&["start", "--from", "roles", "--json"]);
    let seats = lab.seats();
    assert_eq!(seats.len(), 1, "{seats:?}");
    assert_eq!(value(&seats[0], "--effort"), Some("medium"), "{seats:?}");
    assert!(value(&seats[0], "--append-system-prompt").is_some_and(|p| p.contains("ROLE-DUTIES-7")), "{seats:?}");
    assert!(seats[0]["argv"].as_array().unwrap().contains(&json!("--dangerously-skip-permissions")), "{seats:?}");
}

#[test]
fn a_start_without_the_claude_command_names_it_and_creates_nothing() {
    let mut lab = Lab::new("m52-missing", json!({}));
    lab.path = lab.path.split(':').filter(|dir| !dir.starts_with(lab.bin.to_str().unwrap())).collect::<Vec<_>>().join(":");
    let out = lab.run(&lab.start_args());
    lab.assert_failed_cleanly(&out, "unavailable: claude");
    assert!(!lab.ws.state_json_path().exists() || !state_has_agent(&lab.ws.read_state(), "worker"));
}

/// One attempt, no message, no terminal Claude instead, nothing left.
#[track_caller]
fn assert_start_fails(tag: &str, script: Value) {
    let lab = Lab::new(tag, script);
    let out = lab.run(&lab.start_args());
    assert_eq!(lab.seats().len(), 1, "tried once: {}", everything(&out));
    lab.assert_failed_cleanly(&out, ID);
}

#[test]
fn a_start_fails_when_claude_does_not_know_an_option() {
    assert_start_fails("m52-option", json!({"unsupported": "--replay-user-messages"}));
}

#[test]
fn a_start_fails_when_the_handshake_is_refused() {
    assert_start_fails("m52-refused", json!({"initialize": "error"}));
}

#[test]
fn a_start_fails_when_the_handshake_is_never_answered() {
    assert_start_fails("m52-silent", json!({"initialize": "silent"}));
}

#[test]
fn a_seat_without_this_generations_team_tools_is_not_ready_and_gets_no_mail() {
    let lab = Lab::new("m52-tools", json!({"mcp": false}));
    let out = lab.run(&lab.start_args());
    if out.is_success() {
        assert_ne!(out.json()["steps"][0]["readiness"]["ready"], true, "{}", everything(&out));
        let receipt = lab.send("too early");
        assert_eq!((&receipt["live"], &receipt["submission"]), (&json!(false), &json!("not_attempted")), "{receipt}");
    }
    assert_eq!(lab.seats().len(), 1, "{}", everything(&out));
    assert_eq!(lab.prompts(), Vec::<String>::new());
}

// ---- delivery

#[test]
fn an_idle_seat_accepts_each_message_once_and_can_use_its_team_tools() {
    let turn = json!([{"lifecycle": "queued"}, {"lifecycle": "started"}, {"init": {}}, {"replay": true},
        {"tool": {"name": "send_message", "arguments": {"to": "leader", "content": "from-the-seat"}}},
        {"result": {}}, {"lifecycle": "completed"}]);
    let lab = Lab::started("m52-send", json!({"turns": [turn, quick_turn()]}));
    assert_accepted(&lab.send("first 'quoted' \"task\""));
    wait_for_or_panic("the team tool answer", || lab.log().iter().any(|e| e["tool"].is_object()), SOON);
    let tool = lab.log().into_iter().find(|e| e["tool"].is_object()).unwrap();
    assert!(tool["tool"]["error"].is_null() && tool["tool"]["result"]["isError"] != true, "{tool}");
    let inbox = lab.ok(&["inbox", "leader", "-n", "50", "--json"]);
    let mail = inbox["messages"].as_array().unwrap().iter().find(|m| m["content"] == "from-the-seat");
    assert_eq!(mail.expect("the leader has the seat's message")["sender"], "worker", "{inbox}");

    lab.wait_turns(1);
    assert_accepted(&lab.send("second task"));
    let prompts = lab.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(prompts[0].contains("first 'quoted'") && prompts[1].contains("second task"), "{prompts:?}");
    lab.assert_no_repeat();
}

#[test]
fn a_busy_seat_keeps_mail_and_takes_it_in_order_after_the_turn() {
    let lab = Lab::started("m52-busy", json!({"turns": [long_turn("first"), long_turn("second"), quick_turn()]}));
    assert_accepted(&lab.send("task one"));
    assert_busy(&lab.send("task two"));
    assert_busy(&lab.send("task three"));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lab.prompts().len(), 1, "Claude's own queue was used: {:?}", lab.prompts());

    lab.release("first");
    lab.wait_prompts(2);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lab.prompts().len(), 2, "one message at a time: {:?}", lab.prompts());
    lab.release("second");
    lab.wait_prompts(3);
    let prompts = lab.prompts();
    for (prompt, text) in prompts.iter().zip(["task one", "task two", "task three"]) {
        assert!(prompt.contains(text), "{prompts:?}");
    }
    lab.assert_no_repeat();
}

#[test]
fn a_message_without_evidence_is_uncertain_until_its_own_late_evidence() {
    let turn = json!([{"stranger": "started"}, {"init": {}}, {"replay": true}, {"lifecycle": "completed"}, {"text": "x"},
        {"wait": "late"}, {"lifecycle": "started"}, {"wait": "end"}, {"result": {}}]);
    let lab = Lab::started("m52-late", json!({"turns": [turn, quick_turn()]}));
    let same = ["--message-id", "m52-slow"];
    let first = lab.send_as("slow task", &same);
    assert_eq!((&first["submission"], &first["live"]), (&json!("uncertain"), &json!(false)), "{first}");
    assert_busy(&lab.send("next task"));

    lab.release("late");
    // A repeat under the same message id is the same record; it reports what became of it.
    let mut again = Value::Null;
    wait_for_or_panic("late evidence reaches the record", || {
        again = lab.send_as("slow task", &same);
        again["submission"] == "accepted"
    }, SOON);
    assert_eq!((&again["duplicate"], &again["message_id"]), (&json!(true), &first["message_id"]), "{again}");
    assert_eq!(lab.prompts().len(), 1, "it was submitted again: {:?}", lab.prompts());

    lab.release("end");
    lab.wait_prompts(2);
    assert!(lab.prompts()[1].contains("next task"), "{:?}", lab.prompts());
    lab.assert_no_repeat();
}

#[test]
fn a_permission_question_is_denied_without_a_person_and_the_turn_goes_on() {
    let ask = json!({"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "touch x"}, "tool_use_id": "u1"});
    let turn = json!([{"lifecycle": "started"}, {"init": {}}, {"request": ask}, {"result": {}}, {"lifecycle": "completed"}]);
    let lab = Lab::started("m52-ask", json!({"turns": [turn, quick_turn()]}));
    assert_accepted(&lab.send("needs a shell"));
    let answer = |lab: &Lab| lab.received().into_iter().find(|f| f["type"] == "control_response");
    wait_for_or_panic("an answer to the question", || answer(&lab).is_some(), SOON);
    assert_eq!(answer(&lab).unwrap()["response"]["response"]["behavior"], "deny");
    lab.wait_turns(1);
    assert_accepted(&lab.send("carry on"));
    lab.assert_no_repeat();
}

#[test]
fn another_model_or_session_stops_further_submission() {
    for (name, wrong) in [("model", json!({"model": "m2"})), ("session", json!({"session_id": "11111111-2222-4333-8444-555555555555"}))] {
        let turn = json!([{"lifecycle": "started"}, {"init": wrong}, {"result": {}}]);
        let lab = Lab::started(&format!("m52-{name}"), json!({"turns": [turn, quick_turn()]}));
        lab.send("first task");
        lab.wait_prompts(1);
        std::thread::sleep(Duration::from_secs(1));
        let next = lab.send("second task");
        assert_eq!((&next["stored"], &next["live"]), (&json!(true), &json!(false)), "{name}: {next}");
        assert_eq!(lab.prompts().len(), 1, "{name}: {:?}", lab.prompts());
    }
}

#[test]
fn bare_input_is_refused() {
    let lab = Lab::started("m52-bare", json!({}));
    let out = lab.run(&["send", "worker", "--bare", "plain", "--json"]);
    assert!(!out.is_success(), "{}", everything(&out));
    assert_eq!(lab.prompts(), Vec::<String>::new());
}

// ---- the read-only view

#[test]
fn a_reader_sees_typed_frames_and_is_cut_off_when_it_writes() {
    let lab = Lab::started("m52-attach", json!({"turns": [long_turn("go")]}));
    let mut reader = lab.attach(&["--jsonl-envelope"]);
    let mut lines = BufReader::new(reader.stdout.take().unwrap()).lines().map(|line| line.unwrap());
    let first: Value = serde_json::from_str(&lines.next().expect("the opening state")).unwrap();
    // Claude's handshake does not say which model is active, so none is claimed.
    assert_eq!((&first["provider"], &first["payload"]["model"]), (&json!(ID), &Value::Null), "{first}");
    assert_accepted(&lab.send("watched task"));
    lab.release("go");
    let mut kinds = Vec::new();
    for line in lines.by_ref() {
        let envelope: Value = serde_json::from_str(&line).unwrap();
        kinds.push(envelope["kind"].as_str().unwrap().to_owned());
        if envelope["payload"]["type"] == "result" {
            break;
        }
    }
    assert_eq!(kinds.last().map(String::as_str), Some("turn_complete"), "{kinds:?}");

    let before = lab.received().len();
    let frame = json!({"type": "user", "message": {"role": "user", "content": "from the reader"}, "uuid": "u"});
    writeln!(reader.stdin.as_mut().unwrap(), "{frame}").unwrap();
    let left: Vec<String> = lines.collect();
    assert!(!left.join("\n").contains("from the reader"), "{left:?}");
    reader.wait().unwrap();
    assert_eq!(lab.received().len(), before, "a reader's frame reached Claude");
    assert_accepted(&lab.send("the seat is still there"));
}

// ---- stop and restart

#[test]
fn a_preserving_restart_resumes_the_same_session_and_replays_nothing() {
    let lab = Lab::started("m52-resume", json!({}));
    assert_accepted(&lab.send("before the restart"));
    lab.wait_turns(1);
    lab.ok(&["stop", "worker", "--json"]);
    let waiting = lab.run(&["send", "worker", "while stopped", "--detail", "--json"]).json();
    assert_eq!((&waiting["stored"], &waiting["live"]), (&json!(true), &json!(false)), "{waiting}");
    lab.ok(&["start", "worker", "--session", "preserve", "--json"]);
    lab.wait_tools(2);

    let seats = lab.seats();
    assert_eq!(seats.len(), 2, "{seats:?}");
    assert!(value(&seats[0], "--session-id").is_some(), "{seats:?}");
    assert_eq!(value(&seats[1], "--resume"), value(&seats[0], "--session-id"), "{seats:?}");
    assert_eq!(value(&seats[1], "--session-id"), None, "{seats:?}");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(lab.prompts().len(), 1, "stored mail or history was submitted: {:?}", lab.prompts());

    assert_accepted(&lab.send("after the restart"));
    assert_eq!(lab.prompts().len(), 2);
    lab.assert_no_repeat();
}

#[test]
fn a_restart_whose_session_is_gone_fails_and_starts_no_other_session() {
    let lab = Lab::started("m52-gone", json!({}));
    assert_accepted(&lab.send("before the restart"));
    lab.wait_turns(1);
    lab.ok(&["stop", "worker", "--json"]);
    fs::remove_dir_all(lab.bin.join("sessions")).unwrap();
    let out = lab.run(&["start", "worker", "--session", "preserve", "--json"]);
    assert!(!out.is_success(), "{}", everything(&out));
    let seats = lab.seats();
    assert!(seats[1..].iter().all(|s| value(s, "--resume") == value(&seats[0], "--session-id")), "{seats:?}");
    assert_eq!(lab.prompts().len(), 1);
    wait_for_or_panic("no Claude process is left", || !lab.seats().iter().any(|s| alive(s["pid"].as_u64().unwrap())), SOON);
}

#[test]
fn a_stop_closes_the_input_and_signals_only_a_process_that_stays() {
    for stays in [false, true] {
        let lab = Lab::started(if stays { "m52-stays" } else { "m52-stop" }, json!({"ignore_eof": stays}));
        let pid = lab.seats()[0]["pid"].as_u64().unwrap();
        lab.ok(&["stop", "worker", "--json"]);
        assert!(!alive(pid), "stop reported success with Claude still running");
        let left_by_itself = lab.log().iter().any(|e| e["exit"] == 0 && e["pid"] == pid);
        assert_eq!(left_by_itself, !stays, "{:?}", lab.log());
        let after = lab.run(&["send", "worker", "too late", "--detail", "--json"]).json();
        assert_eq!((&after["stored"], &after["live"]), (&json!(true), &json!(false)), "{after}");
        assert_eq!((lab.seats().len(), lab.prompts().len()), (1, 0));
    }
}
