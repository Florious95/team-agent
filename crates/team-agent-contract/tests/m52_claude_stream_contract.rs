//! M52 · backend:host-contract/claude-stream-worker at the public leaf: which name selects it, what
//! the native command is given, and what the conversation does with each frame. Pure: no process.
//! Frame shapes and order were taken from Claude Code 2.1.353 against a mock model.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
use serde_json::{json, Value};
use std::collections::BTreeSet;
use team_agent_contract::contract::{descriptor::OmittedModel, types::Support};
use team_agent_contract::providers::{structured_leaf, Invocation, Launch, ModelVerification, Session, StructuredLeaf, Tools};
use team_agent_contract::structured::{Dialect, Event};

const ID: &str = "claude_stream";
const MODEL: &str = "claude-haiku-5-5";
const OLD: &str = "7d9f3c1e-52aa-4b0e-9b1c-0c5f4be4a001";
const OTHER: &str = "11111111-2222-4333-8444-555555555555";

fn leaf() -> &'static StructuredLeaf {
    structured_leaf(ID).expect("registered")
}

fn launch() -> &'static Launch {
    leaf().launch.require(ID).expect("claude_stream can be launched")
}

fn session(generation: u64) -> Session {
    let arguments = ["contract-mcp", "--workspace", "/work/project", "--team", "current", "--seat", "worker",
        "--instance", "instance-a", "--generation", &generation.to_string()].map(String::from).to_vec();
    Session {
        cwd: "/work/project".into(),
        tools: Tools { executable: "/opt/ta/team-agent".into(), arguments, environment: [("TA_K".into(), "v".into())].into() },
        model: MODEL.into(),
        effort: None,
        prompt: "You check\n\"arithmetic\".".into(),
        bypass: false,
        resume: None,
        arguments: vec![],
    }
}

fn invoke(session: &Session) -> Invocation {
    (launch().invocation)(session).unwrap_or_else(|e| panic!("{e:?}"))
}

/// The value of an option, as `--option value` or `--option=value`.
fn value<'a>(args: &'a [String], option: &str) -> Option<&'a str> {
    let at = args.iter().position(|arg| arg == option || arg.starts_with(&format!("{option}=")))?;
    args[at].split_once('=').map(|(_, v)| v).or_else(|| args.get(at + 1).map(String::as_str))
}

fn has(args: &[String], option: &str) -> bool {
    value(args, option).is_some() || args.last().is_some_and(|last| last == option)
}

fn uuid(text: &str) -> bool {
    text.len() == 36 && text.char_indices().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() })
}

// ---- the name and the native command

#[test]
fn only_the_exact_id_names_a_launchable_worker_leaf() {
    for name in ["claude", "claude_code", "claude-code", "claude_tui", "claude-stream", "CLAUDE_STREAM", "claude_stream "] {
        assert!(structured_leaf(name).is_none(), "{name:?}");
    }
    let d = &leaf().descriptor;
    assert_eq!((d.identity.id, d.identity.binary), (ID, "claude"));
    assert!(matches!(d.identity.leader, Support::Unverified(_)), "not verified as a leader");
    assert!(matches!(d.model.omitted, OmittedModel::Reject), "a role must name its model");
    assert!(d.auth.subscription.is_supported() && !d.auth.official_api.is_supported() && !d.auth.compatible_api.is_supported());
    launch();
}

#[test]
fn a_new_seat_is_a_two_way_stream_with_its_role_model_and_team_tools() {
    let s = session(1);
    let args = invoke(&s).arguments;
    assert!(has(&args, "-p") || has(&args, "--print"), "{args:?}");
    for switch in ["--verbose", "--replay-user-messages"] {
        assert!(has(&args, switch), "{switch}: {args:?}");
    }
    for (option, expected) in [("--input-format", "stream-json"), ("--output-format", "stream-json"),
        ("--permission-prompt-tool", "stdio"), ("--permission-mode", "default"), ("--model", MODEL)] {
        assert_eq!(value(&args, option), Some(expected), "{args:?}");
    }
    assert!(value(&args, "--append-system-prompt").expect("role prompt").contains(&s.prompt), "{args:?}");
    assert!(value(&args, "--allowedTools").expect("team tools").contains("mcp__team_orchestrator"), "{args:?}");
    let config: Value = serde_json::from_str(value(&args, "--mcp-config").expect("tool server")).expect("inline JSON");
    let server = &config["mcpServers"]["team_orchestrator"];
    assert_eq!(server["command"], "/opt/ta/team-agent", "{config}");
    assert_eq!(server["args"], json!(s.tools.arguments), "{config}");
    assert_eq!(server["env"]["TA_K"], "v", "{config}");
    for absent in ["--effort", "--dangerously-skip-permissions", "--resume", "--continue", "--bare"] {
        assert!(!has(&args, absent), "{absent}: {args:?}");
    }
}

#[test]
fn effort_and_bypass_are_carried_only_when_the_role_asks() {
    let args = invoke(&Session { effort: Some("high".into()), bypass: true, ..session(1) }).arguments;
    assert_eq!(value(&args, "--effort"), Some("high"), "{args:?}");
    assert!(has(&args, "--dangerously-skip-permissions"), "{args:?}");
    assert_ne!(value(&args, "--permission-mode"), Some("default"), "{args:?}");
}

#[test]
fn each_generation_has_its_own_stable_session_and_a_resume_keeps_the_old_one() {
    let id = |s: &Session| {
        let args = invoke(s).arguments;
        assert!(!has(&args, "--resume"), "{args:?}");
        value(&args, "--session-id").expect("preassigned session").to_owned()
    };
    let first = id(&session(1));
    assert!(uuid(&first), "{first}");
    assert_eq!(first, id(&session(1)), "the same generation asks for the same session");
    assert_ne!(first, id(&session(2)), "a later generation gets another session");

    let args = invoke(&Session { resume: Some(OLD.into()), ..session(2) }).arguments;
    assert_eq!(value(&args, "--resume"), Some(OLD), "{args:?}");
    assert!(!has(&args, "--session-id") && !has(&args, "--fork-session"), "{args:?}");
}

#[test]
fn a_parent_session_and_api_keys_do_not_reach_the_native_process() {
    for resume in [None, Some(OLD.to_owned())] {
        let environment = invoke(&Session { resume, ..session(1) }).environment;
        for key in ["CLAUDECODE", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
            assert!(environment.remove.contains(key) && !environment.set.contains_key(key), "{key}");
        }
    }
}

// ---- the conversation

struct Talk {
    dialect: Box<dyn Dialect>,
    session: String,
    opening: Value,
}

fn show(event: Event) -> Value {
    match event {
        Event::Write(frame) => json!({"write": frame}),
        Event::Ready { session, model } => json!({"ready": session, "model": model}),
        Event::Accepted { token } => json!({"accepted": token}),
        Event::Rejected { token, reason } => json!({"rejected": token, "reason": reason}),
        Event::Finished { token, .. } => json!({"finished": token}),
        Event::Failed { reason } => json!({"failed": reason}),
    }
}

impl Talk {
    /// Opened, with the first control request not answered yet.
    fn opened(s: Session) -> Self {
        let args = invoke(&s).arguments;
        let session = value(&args, "--session-id").or(value(&args, "--resume")).unwrap().to_owned();
        let mut dialect = (launch().dialect)(&s).expect("dialect");
        let mut frames = dialect.open();
        assert_eq!(frames.len(), 1, "only the control handshake is written first: {frames:?}");
        let opening = frames.remove(0);
        assert_eq!((&opening["type"], &opening["request"]["subtype"]), (&json!("control_request"), &json!("initialize")), "{opening}");
        assert!(opening["request_id"].as_str().is_some_and(|id| !id.is_empty()), "{opening}");
        Self { dialect, session, opening }
    }

    fn ready_with(s: Session) -> Self {
        let mut talk = Self::opened(s);
        let events = talk.feed(talk.answer("success"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["ready"], talk.session, "the session it was started with");
        assert!(talk.dialect.idle());
        talk
    }

    fn ready() -> Self {
        Self::ready_with(session(1))
    }

    fn answer(&self, subtype: &str) -> Value {
        json!({"type": "control_response", "response": {"subtype": subtype, "request_id": self.opening["request_id"],
            "response": {"commands": [], "models": []}, "error": "scripted refusal"}})
    }

    /// Feed one frame. A frame the dialect refuses is no event.
    fn feed(&mut self, frame: Value) -> Vec<Value> {
        self.dialect.receive(&frame).map(|events| events.into_iter().map(show).collect()).unwrap_or_default()
    }

    /// Submit one message; its uuid is returned.
    fn submit(&mut self, token: &str, text: &str) -> String {
        let frames = self.dialect.submit(token, text).expect("ready and idle");
        assert_eq!(frames.len(), 1, "one message is one line: {frames:?}");
        let frame = &frames[0];
        assert_eq!((&frame["type"], &frame["message"]["role"]), (&json!("user"), &json!("user")), "{frame}");
        let content = &frame["message"]["content"];
        let said = content.as_str().or(content[0]["text"].as_str()).expect("text content");
        assert_eq!(said, text, "{frame}");
        let id = frame["uuid"].as_str().expect("its own uuid").to_owned();
        assert!(uuid(&id), "{frame}");
        assert!(!self.dialect.idle(), "in flight");
        id
    }

    fn lifecycle(&self, id: &str, state: &str) -> Value {
        json!({"type": "command_lifecycle", "command_uuid": id, "state": state, "uuid": OTHER, "session_id": self.session})
    }

    fn init(&self) -> Value {
        json!({"type": "system", "subtype": "init", "session_id": self.session, "model": MODEL, "permissionMode": "default",
            "tools": [], "mcp_servers": [{"name": "team_orchestrator", "status": "connected"}]})
    }

    fn result(&self, failed: bool) -> Value {
        json!({"type": "result", "subtype": if failed { "error_during_execution" } else { "success" }, "is_error": failed,
            "session_id": self.session, "result": "done", "permission_denials": []})
    }

    fn accepted(&mut self, token: &str) -> String {
        let id = self.submit(token, "work");
        assert_eq!(self.feed(self.lifecycle(&id, "started")), [json!({"accepted": token})]);
        id
    }

    /// Feed a frame that must end the conversation; the reason is returned.
    fn fails(&mut self, frame: Value) -> String {
        match self.dialect.receive(&frame) {
            Err(reason) => reason,
            Ok(events) => events.into_iter().find_map(|event| match event {
                Event::Failed { reason } => Some(reason),
                _ => None,
            }).unwrap_or_else(|| panic!("no failure after {frame}")),
        }
    }

    fn refuses_input(&mut self) {
        assert!(self.dialect.submit("late", "late").is_err(), "nothing may be submitted now");
    }
}

fn replay(session: &str, id: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "work"}]}, "uuid": id,
        "session_id": session, "isReplay": true})
}

fn assistant(session: &str, block: Value) -> Value {
    json!({"type": "assistant", "message": {"role": "assistant", "model": MODEL, "content": [block]}, "session_id": session})
}

#[test]
fn it_is_ready_only_after_the_matching_control_answer() {
    let mut talk = Talk::opened(session(1));
    talk.refuses_input();
    let mut stranger = talk.answer("success");
    stranger["response"]["request_id"] = json!("someone-else");
    for frame in [stranger, talk.init()] {
        assert_eq!(talk.feed(frame.clone()), Vec::<Value>::new(), "{frame}");
        talk.refuses_input();
    }
    let events = talk.feed(talk.answer("success"));
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["ready"], talk.session);
    let model = events[0]["model"].as_str();
    let verified = (launch().accept_model)(MODEL, model).unwrap_or_else(|e| panic!("the reported model {model:?} is the role's: {e}"));
    assert_eq!(matches!(verified, ModelVerification::Verified), model.is_some(), "only a reported model is verified");
    assert!((launch().accept_model)(MODEL, Some("claude-opus-5-6")).is_err(), "another model is not");
    talk.submit("t1", "work");
}

#[test]
fn a_refused_handshake_or_a_missing_resume_session_fails_with_the_natives_words() {
    let mut refused = Talk::opened(session(1));
    let answer = refused.answer("error");
    let mut missing = Talk::opened(Session { resume: Some(OLD.into()), ..session(2) });
    // The real CLI answers a missing session with this result instead of the handshake, then exits.
    let gone = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "num_turns": 0,
        "session_id": OLD, "errors": [format!("No conversation found with session ID: {OLD}")]});
    for (talk, frame, words) in [(&mut refused, answer, "scripted refusal"), (&mut missing, gone, "No conversation found")] {
        let reason = talk.fails(frame);
        assert!(reason.contains(words), "{reason}");
        talk.refuses_input();
    }
}

#[test]
fn queued_or_started_for_this_message_accepts_it_once_and_the_result_ends_the_turn() {
    for first in ["queued", "started"] {
        let mut talk = Talk::ready();
        let id = talk.submit("t1", "line one\nline \"two\"");
        assert_eq!(talk.feed(talk.lifecycle(&id, first)), [json!({"accepted": "t1"})], "{first}");
        let session = talk.session.clone();
        for frame in [talk.lifecycle(&id, "started"), talk.init(), replay(&session, &id),
            assistant(&session, json!({"type": "text", "text": "ok"}))] {
            assert_eq!(talk.feed(frame.clone()), Vec::<Value>::new(), "{frame}");
            assert!(!talk.dialect.idle(), "{frame}");
        }
        talk.refuses_input();
        assert_eq!(talk.feed(talk.result(false)), [json!({"finished": "t1"})]);
        assert!(talk.dialect.idle());
        // The real CLI reports `completed` after the result, possibly during the next message.
        let next = talk.submit("t2", "again");
        assert_ne!(id, next, "a uuid is used once");
        assert_eq!(talk.feed(talk.lifecycle(&id, "completed")), Vec::<Value>::new());
        assert_eq!(talk.feed(talk.lifecycle(&next, "queued")), [json!({"accepted": "t2"})]);
    }
}

#[test]
fn nothing_else_counts_as_acceptance_and_late_evidence_still_does() {
    let mut talk = Talk::ready_with(Session { resume: Some(OLD.into()), ..session(2) });
    let id = talk.submit("t1", "work");
    let session = talk.session.clone();
    for frame in [
        talk.lifecycle(&id, "completed"),
        replay(&session, &id),
        talk.lifecycle(OTHER, "queued"),
        talk.lifecycle(OTHER, "started"),
        replay(&session, OTHER),
        assistant(&session, json!({"type": "text", "text": "old reply"})),
        talk.init(),
        talk.result(false),
    ] {
        assert_eq!(talk.feed(frame.clone()), Vec::<Value>::new(), "{frame}");
        assert!(!talk.dialect.idle(), "still in flight after {frame}");
        talk.refuses_input();
    }
    assert_eq!(talk.feed(talk.lifecycle(&id, "started")), [json!({"accepted": "t1"})]);
}

#[test]
fn a_failed_turn_ends_and_the_next_message_can_follow() {
    let mut talk = Talk::ready();
    talk.accepted("t1");
    assert_eq!(talk.feed(talk.result(true)), [json!({"finished": "t1"})]);
    talk.accepted("t2");
}

#[test]
fn a_permission_question_is_answered_at_once_by_the_roles_choice() {
    let input = json!({"command": "touch x", "nested": {"k": [1, null]}});
    for bypass in [false, true] {
        let mut talk = Talk::ready_with(Session { bypass, ..session(1) });
        talk.accepted("t1");
        let events = talk.feed(json!({"type": "control_request", "request_id": "ask-1", "request":
            {"subtype": "can_use_tool", "tool_name": "Bash", "input": input, "tool_use_id": "u1"}}));
        assert_eq!(events.len(), 1, "one answer: {events:?}");
        let answer = &events[0]["write"];
        assert_eq!(answer["type"], "control_response", "{answer}");
        assert_eq!((&answer["response"]["subtype"], &answer["response"]["request_id"]), (&json!("success"), &json!("ask-1")), "{answer}");
        let decision = &answer["response"]["response"];
        if bypass {
            assert_eq!((&decision["behavior"], &decision["updatedInput"]), (&json!("allow"), &input), "{answer}");
        } else {
            assert_eq!(decision["behavior"], "deny", "{answer}");
            assert!(decision["message"].as_str().is_some_and(|m| !m.trim().is_empty()), "{answer}");
        }
        // The real CLI echoes the answer it took.
        assert_eq!(talk.feed(answer.clone()), Vec::<Value>::new());
        assert_eq!(talk.feed(talk.result(false)), [json!({"finished": "t1"})]);
    }
}

#[test]
fn an_unsupported_control_request_gets_an_error_answer() {
    for bypass in [false, true] {
        let mut talk = Talk::ready_with(Session { bypass, ..session(1) });
        for subtype in ["hook_callback", "mcp_message", "invented_later"] {
            let events = talk.feed(json!({"type": "control_request", "request_id": subtype, "request": {"subtype": subtype}}));
            assert_eq!(events.len(), 1, "{subtype}: {events:?}");
            let answer = &events[0]["write"]["response"];
            assert_eq!((&answer["subtype"], &answer["request_id"]), (&json!("error"), &json!(subtype)), "{events:?}");
            assert!(answer["error"].as_str().is_some_and(|e| !e.is_empty()), "{events:?}");
        }
        assert!(talk.dialect.idle(), "a question is not a turn");
    }
}

#[test]
fn another_session_or_model_is_an_error_and_stops_submission() {
    for (field, wrong) in [("session_id", OTHER), ("model", "claude-opus-5-6")] {
        let mut talk = Talk::ready();
        talk.accepted("t1");
        let mut init = talk.init();
        init[field] = json!(wrong);
        assert!(!talk.fails(init).is_empty(), "{field}");
        talk.feed(talk.result(false));
        talk.refuses_input();
    }
}

#[test]
fn message_uuids_never_repeat_across_restarts_of_the_same_session() {
    let mut seen = BTreeSet::new();
    for restart in 0..3 {
        let mut talk = Talk::ready_with(Session { resume: Some(OLD.into()), ..session(2 + restart) });
        for turn in 0..3 {
            let id = talk.accepted(&format!("{restart}-{turn}"));
            assert!(seen.insert(id.clone()), "{id} was used before");
            talk.feed(talk.result(false));
        }
    }
}

#[test]
fn each_frame_has_the_envelope_kind_a_reader_expects() {
    let talk = Talk::ready();
    let session = talk.session.clone();
    let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "x"}});
    let tool_result = json!({"type": "user", "session_id": session, "message": {"role": "user", "content":
        [{"type": "tool_result", "tool_use_id": "u1", "content": "no", "is_error": true}]}});
    for (kind, frame) in [
        ("delta", json!({"type": "stream_event", "session_id": session, "event": delta})),
        ("tool", assistant(&session, json!({"type": "tool_use", "id": "u1", "name": "Bash", "input": {}}))),
        ("tool", tool_result),
        ("request", json!({"type": "control_request", "request_id": "r", "request": {"subtype": "can_use_tool"}})),
        ("response", talk.answer("success")),
        ("turn_complete", talk.result(false)),
        ("error", talk.result(true)),
        ("activity", talk.init()),
        ("activity", talk.lifecycle(OTHER, "started")),
        ("activity", replay(&session, OTHER)),
        ("activity", assistant(&session, json!({"type": "text", "text": "x"}))),
    ] {
        assert_eq!(talk.dialect.kind(&frame), kind, "{frame}");
    }
}
