//! M52 PR0 · backend:terminal/acp-dialect. The provider-neutral ACP version 1 dialect is pure:
//! frames in, events out. Request ids are read back from the frames it writes, never assumed.
//! The last two tests hold a real stdio conversation with the scripted ACP peer.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
use serde_json::{json, Value};
use team_agent_contract::structured::acp::{Acp, Options, Receipt};
use team_agent_contract::structured::{Dialect, Event};

fn options() -> Options {
    Options {
        cwd: "/work/project".into(),
        mcp_servers: vec![json!({"name": "team", "command": "/bin/tool", "args": ["mcp"], "env": []})],
        meta: None,
        preamble: None,
        resume: None,
        bypass: false,
        receipt: None,
    }
}

fn show(event: Event) -> Value {
    match event {
        Event::Write(frame) => json!({"write": frame}),
        Event::Ready { session, model } => json!({"ready": session, "model": model}),
        Event::Accepted { token } => json!({"accepted": token}),
        Event::Rejected { token, reason } => json!({"rejected": token, "reason": reason}),
        Event::Finished { token, outcome } => json!({"finished": token, "outcome": outcome}),
        Event::Failed { reason } => json!({"failed": reason}),
    }
}

/// Feed one frame. A dialect may refuse a frame it cannot use; that is no event.
fn feed(acp: &mut Acp, frame: Value) -> Vec<Value> {
    acp.receive(&frame).map(|events| events.into_iter().map(show).collect()).unwrap_or_default()
}

fn answer(request: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
}

fn failure(request: &Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32000, "message": message}})
}

fn update(session: &str, body: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": body}})
}

fn chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

fn initialized(load: bool) -> Value {
    json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": load}, "authMethods": [{"id": "login"}]})
}

/// Open up to the session request, which is returned.
fn opening(acp: &mut Acp) -> Value {
    let frames = acp.open();
    assert_eq!(frames.len(), 1, "only initialize before its answer: {frames:?}");
    let events = feed(acp, answer(&frames[0], initialized(true)));
    assert_eq!(events.len(), 1, "one session request, not ready yet: {events:?}");
    events[0]["write"].clone()
}

fn ready(options: Options) -> Acp {
    let mut acp = Acp::new(options);
    let request = opening(&mut acp);
    let events = feed(&mut acp, answer(&request, json!({"sessionId": "s1"})));
    assert!(events.iter().any(|e| e.get("ready").is_some()), "{events:?}");
    acp
}

fn submit(acp: &mut Acp, token: &str, text: &str) -> Value {
    let mut frames = acp.submit(token, text).expect("ready and idle");
    assert_eq!(frames.len(), 1, "exactly one prompt frame: {frames:?}");
    let frame = frames.remove(0);
    assert_eq!(frame["method"], "session/prompt", "{frame}");
    frame
}

fn text(prompt: &Value) -> &str {
    let blocks = prompt["params"]["prompt"].as_array().expect("prompt blocks");
    assert_eq!(blocks.len(), 1, "one text block: {prompt}");
    assert_eq!(blocks[0]["type"], "text", "{prompt}");
    blocks[0]["text"].as_str().unwrap()
}

fn done(token: &str, outcome: &str) -> Value {
    json!({"finished": token, "outcome": outcome})
}

// ---- opening

#[test]
fn a_new_session_is_opened_in_order_and_reports_session_and_model() {
    for (models, expected) in [(json!({"currentModelId": "m1"}), json!("m1")), (Value::Null, Value::Null)] {
        let mut acp = Acp::new(options());
        let first = acp.open();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["jsonrpc"], "2.0");
        assert_eq!(first[0]["method"], "initialize");
        assert_eq!(first[0]["params"]["protocolVersion"], 1);
        let can = &first[0]["params"]["clientCapabilities"];
        for ability in ["/fs/readTextFile", "/fs/writeTextFile", "/terminal"] {
            assert_ne!(can.pointer(ability), Some(&json!(true)), "{ability} is not offered");
        }
        assert_eq!(acp.submit("t", "early").unwrap_err(), "not_ready");

        let events = feed(&mut acp, answer(&first[0], initialized(false)));
        assert_eq!(events.len(), 1, "{events:?}");
        let request = &events[0]["write"];
        assert_eq!(request["method"], "session/new");
        assert_eq!(request["params"]["cwd"], "/work/project");
        assert_eq!(request["params"]["mcpServers"], json!(options().mcp_servers));
        assert!(request["params"].get("_meta").is_none_or(Value::is_null), "no meta was given: {request}");
        assert_eq!(acp.submit("t", "early").unwrap_err(), "not_ready");

        let mut result = json!({"sessionId": "s1"});
        if !models.is_null() {
            result["models"] = models;
        }
        assert_eq!(feed(&mut acp, answer(request, result)), [json!({"ready": "s1", "model": expected})]);
        assert!(acp.idle());
    }
}

#[test]
fn meta_reaches_the_session_request_unchanged_for_new_and_resumed_sessions() {
    let meta = json!({"rules": "be brief", "nested": {"k": [1, null]}});
    for resume in [None, Some("old".to_string())] {
        let mut acp = Acp::new(Options { meta: Some(meta.clone()), resume, ..options() });
        assert_eq!(opening(&mut acp)["params"]["_meta"], meta);
    }
}

#[test]
fn a_resumed_session_is_loaded_and_its_history_is_no_evidence() {
    let mut acp = Acp::new(Options { resume: Some("old".into()), preamble: Some("ROLE".into()), ..options() });
    let request = opening(&mut acp);
    assert_eq!(request["method"], "session/load");
    assert_eq!(request["params"]["sessionId"], "old");
    assert_eq!(request["params"]["cwd"], "/work/project");
    assert_eq!(request["params"]["mcpServers"], json!(options().mcp_servers));
    // History before the answer, with and without the replay mark.
    for body in [json!({"sessionUpdate": "user_message_chunk"}), chunk("old reply")] {
        assert_eq!(feed(&mut acp, update("old", body)), Vec::<Value>::new());
    }
    assert_eq!(acp.submit("t", "early").unwrap_err(), "not_ready");
    let result = json!({"models": {"currentModelId": "m1"}});
    assert_eq!(feed(&mut acp, answer(&request, result)), [json!({"ready": "old", "model": "m1"})]);
    let prompt = submit(&mut acp, "t1", "hello");
    assert_eq!(prompt["params"]["sessionId"], "old");
    assert_eq!(text(&prompt), "hello", "a resumed session does not get the preamble again");
}

#[test]
fn opening_failures_keep_the_peers_words_and_never_log_in() {
    let refused = "Authentication required: run login first";
    let init = |acp: &mut Acp| acp.open().remove(0);
    let mut cases: Vec<(&str, Acp, Vec<Value>, &str)> = Vec::new();

    let mut acp = Acp::new(options());
    let first = init(&mut acp);
    let events = feed(&mut acp, answer(&first, json!({"protocolVersion": 2, "agentCapabilities": {}})));
    cases.push(("version", acp, events, ""));

    let mut acp = Acp::new(options());
    let first = init(&mut acp);
    let events = feed(&mut acp, failure(&first, "cannot initialize"));
    cases.push(("initialize", acp, events, "cannot initialize"));

    for capabilities in [json!({"loadSession": false}), json!({})] {
        let mut acp = Acp::new(Options { resume: Some("old".into()), ..options() });
        let first = init(&mut acp);
        let events = feed(&mut acp, answer(&first, json!({"protocolVersion": 1, "agentCapabilities": capabilities})));
        cases.push(("no resume ability", acp, events, ""));
    }
    for resume in [None, Some("old".to_string())] {
        let mut acp = Acp::new(Options { resume, ..options() });
        let request = opening(&mut acp);
        let events = feed(&mut acp, failure(&request, refused));
        cases.push(("session", acp, events, refused));
    }

    for (name, mut acp, events, words) in cases {
        assert_eq!(events.len(), 1, "{name}: only the failure, no further frame: {events:?}");
        let reason = events[0]["failed"].as_str().unwrap_or_else(|| panic!("{name}: {events:?}"));
        assert!(!reason.is_empty() && reason.contains(words), "{name}: {reason}");
        assert_eq!(acp.submit("t", "x").unwrap_err(), "not_ready", "{name}");
    }
}

// ---- one prompt at a time

#[test]
fn one_prompt_is_in_flight_and_busy_writes_nothing() {
    let mut acp = ready(options());
    let first = submit(&mut acp, "t1", "one");
    assert_eq!(first["params"]["sessionId"], "s1");
    assert_eq!(text(&first), "one");
    assert!(!acp.idle());
    assert_eq!(acp.submit("t2", "two").unwrap_err(), "busy");
    feed(&mut acp, update("s1", chunk("working")));
    assert_eq!(acp.submit("t2", "two").unwrap_err(), "busy", "acceptance does not free the session");
    assert_eq!(feed(&mut acp, answer(&first, json!({"stopReason": "end_turn"}))), [done("t1", "end_turn")]);
    assert!(acp.idle());
    let second = submit(&mut acp, "t2", "two");
    assert_eq!(text(&second), "two");
    assert_ne!(second["id"], first["id"]);
}

#[test]
fn the_preamble_goes_before_the_first_prompt_of_a_new_session_only() {
    let mut acp = ready(Options { preamble: Some("ROLE".into()), ..options() });
    let first = submit(&mut acp, "t1", "one");
    assert_eq!(text(&first), "ROLE\n\none");
    feed(&mut acp, answer(&first, json!({"stopReason": "end_turn"})));
    assert_eq!(text(&submit(&mut acp, "t2", "two")), "two");
}

// ---- acceptance

#[test]
fn each_kind_of_turn_evidence_accepts_once() {
    let evidence = [
        chunk("hi"),
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "x"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
        json!({"sessionUpdate": "plan", "entries": []}),
    ];
    for body in evidence {
        let mut acp = ready(options());
        assert_eq!(feed(&mut acp, update("s1", body.clone())), Vec::<Value>::new(), "nothing in flight: {body}");
        let prompt = submit(&mut acp, "t1", "one");
        assert_eq!(feed(&mut acp, update("s1", body.clone())), [json!({"accepted": "t1"})], "{body}");
        assert_eq!(feed(&mut acp, update("s1", body.clone())), Vec::<Value>::new(), "accepted once: {body}");
        assert_eq!(feed(&mut acp, answer(&prompt, json!({"stopReason": "max_tokens"}))), [done("t1", "max_tokens")]);
    }
}

#[test]
fn a_bare_answer_accepts_then_finishes_and_an_error_rejects_or_ends() {
    let mut acp = ready(options());
    let prompt = submit(&mut acp, "t1", "one");
    let events = feed(&mut acp, answer(&prompt, json!({"stopReason": "refusal"})));
    assert_eq!(events, [json!({"accepted": "t1"}), done("t1", "refusal")]);

    let prompt = submit(&mut acp, "t2", "two");
    let events = feed(&mut acp, failure(&prompt, "overloaded"));
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["rejected"], "t2", "{events:?}");
    assert!(acp.idle(), "a rejected prompt frees the session");

    let prompt = submit(&mut acp, "t3", "three");
    feed(&mut acp, update("s1", chunk("partial")));
    assert_eq!(feed(&mut acp, failure(&prompt, "overloaded")), [done("t3", "error")]);
    assert!(acp.idle());
    submit(&mut acp, "t4", "four");
}

#[test]
fn replay_bookkeeping_and_foreign_traffic_are_no_evidence() {
    let mut replay = update("s1", chunk("old"));
    replay["params"]["_meta"] = json!({"isReplay": true});
    let mut inner = update("s1", chunk("old"));
    inner["params"]["update"]["_meta"] = json!({"isReplay": true});
    let frames = [
        replay,
        inner,
        update("s1", json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "one"}})),
        update("s1", json!({"sessionUpdate": "available_commands_update", "availableCommands": []})),
        update("s1", json!({"sessionUpdate": "current_mode_update", "currentModeId": "ask"})),
        update("s1", json!({"sessionUpdate": "session_info_update", "title": "one"})),
        update("other", chunk("not ours")),
        json!({"jsonrpc": "2.0", "method": "vendor/queue", "params": {"sessionId": "s1", "running": "p1"}}),
        json!({"jsonrpc": "2.0", "id": "never-sent", "result": {"stopReason": "end_turn"}}),
        json!({"jsonrpc": "2.0", "id": 987_654, "error": {"code": -1, "message": "stale"}}),
    ];
    let mut acp = ready(options());
    let prompt = submit(&mut acp, "t1", "one");
    for frame in frames {
        assert_eq!(feed(&mut acp, frame.clone()), Vec::<Value>::new(), "{frame}");
        assert!(!acp.idle(), "still in flight after {frame}");
    }
    let events = feed(&mut acp, answer(&prompt, json!({"stopReason": "end_turn"})));
    assert_eq!(events, [json!({"accepted": "t1"}), done("t1", "end_turn")]);
}

#[test]
fn a_repeated_answer_of_an_earlier_prompt_does_not_touch_the_current_turn() {
    let mut acp = ready(options());
    let first = submit(&mut acp, "t1", "one");
    feed(&mut acp, answer(&first, json!({"stopReason": "end_turn"})));
    let second = submit(&mut acp, "t2", "two");
    for stale in [answer(&first, json!({"stopReason": "end_turn"})), failure(&first, "late")] {
        assert_eq!(feed(&mut acp, stale), Vec::<Value>::new());
        assert!(!acp.idle());
    }
    let events = feed(&mut acp, answer(&second, json!({"stopReason": "end_turn"})));
    assert_eq!(events, [json!({"accepted": "t2"}), done("t2", "end_turn")]);
}

#[test]
fn only_a_declared_receipt_with_a_turn_id_accepts() {
    let declared = || Options {
        receipt: Some(Receipt { method: "vendor/queue".into(), pointer: "/state/running".into() }),
        ..options()
    };
    let notice = |method: &str, session: &str, running: Value| {
        json!({"jsonrpc": "2.0", "method": method, "params": {"sessionId": session, "state": {"running": running}}})
    };
    let mut acp = ready(declared());
    assert_eq!(feed(&mut acp, notice("vendor/queue", "s1", json!("p0"))), Vec::<Value>::new(), "nothing in flight");
    submit(&mut acp, "t1", "one");
    for frame in [
        notice("vendor/queue", "s1", json!("")),
        notice("vendor/queue", "s1", Value::Null),
        notice("vendor/queue", "s1", json!(7)),
        notice("vendor/other", "s1", json!("p1")),
        notice("vendor/queue", "other", json!("p1")),
        json!({"jsonrpc": "2.0", "method": "vendor/queue", "params": {"sessionId": "s1"}}),
    ] {
        assert_eq!(feed(&mut acp, frame.clone()), Vec::<Value>::new(), "{frame}");
    }
    assert_eq!(feed(&mut acp, notice("vendor/queue", "s1", json!("p1"))), [json!({"accepted": "t1"})]);
    assert_eq!(feed(&mut acp, notice("vendor/queue", "s1", json!("p1"))), Vec::<Value>::new());
    assert!(!acp.idle(), "a receipt does not end the turn");
}

// ---- requests from the peer

#[test]
fn a_permission_request_is_answered_at_once_and_counts_as_evidence() {
    let kinds = |list: &[&str]| -> Value {
        list.iter().map(|kind| json!({"optionId": format!("id-{kind}"), "name": kind, "kind": kind})).collect()
    };
    let all = ["allow_always", "allow_once", "reject_always", "reject_once"];
    let chosen = |kind: &str| json!({"outcome": "selected", "optionId": format!("id-{kind}")});
    let cancelled = json!({"outcome": "cancelled"});
    for (bypass, offered, outcome) in [
        (false, kinds(&all), chosen("reject_once")),
        (false, kinds(&["allow_once", "reject_always"]), cancelled.clone()),
        (false, json!([]), cancelled.clone()),
        (true, kinds(&all), chosen("allow_once")),
        (true, kinds(&["allow_always", "reject_once"]), cancelled.clone()),
    ] {
        let mut acp = ready(Options { bypass, ..options() });
        let prompt = submit(&mut acp, "t1", "one");
        let events = feed(&mut acp, json!({"jsonrpc": "2.0", "id": 0, "method": "session/request_permission",
            "params": {"sessionId": "s1", "toolCall": {"toolCallId": "c1"}, "options": offered}}));
        let writes: Vec<&Value> = events.iter().filter_map(|e| e.get("write")).collect();
        assert_eq!(writes, [&json!({"jsonrpc": "2.0", "id": 0, "result": {"outcome": outcome}})], "bypass={bypass} {offered}");
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events.contains(&json!({"accepted": "t1"})), "{events:?}");
        let events = feed(&mut acp, answer(&prompt, json!({"stopReason": "cancelled"})));
        assert_eq!(events, [done("t1", "cancelled")], "a refused turn ends; nothing is resubmitted");
    }
}

#[test]
fn any_other_request_gets_method_not_found_with_its_own_id() {
    let mut acp = ready(options());
    submit(&mut acp, "t1", "one");
    for (id, method) in [(json!("abc"), "fs/read_text_file"), (json!(3), "terminal/create"), (json!(4), "vendor/ask")] {
        let events = feed(&mut acp, json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {"sessionId": "s1"}}));
        assert_eq!(events.len(), 1, "{method}: {events:?}");
        assert_eq!(events[0]["write"]["id"], id, "{method}");
        assert_eq!(events[0]["write"]["error"]["code"], -32601, "{method}: {events:?}");
        assert!(!acp.idle());
    }
}

// ---- envelope kinds and determinism

#[test]
fn every_frame_has_one_envelope_kind() {
    let acp = ready(options());
    let of = |name: &str| update("s1", json!({"sessionUpdate": name}));
    for (frame, kind) in [
        (of("agent_message_chunk"), "delta"),
        (of("agent_thought_chunk"), "delta"),
        (of("tool_call"), "tool"),
        (of("tool_call_update"), "tool"),
        (of("plan"), "tool"),
        (json!({"id": 1, "method": "session/request_permission", "params": {}}), "request"),
        (json!({"id": 2, "method": "fs/read_text_file", "params": {}}), "request"),
        (json!({"id": 3, "result": {"stopReason": "end_turn"}}), "turn_complete"),
        (json!({"id": 4, "result": {"sessionId": "s1"}}), "response"),
        (json!({"id": 5, "error": {"code": -1, "message": "x"}}), "error"),
        (of("available_commands_update"), "activity"),
        (json!({"method": "vendor/notice", "params": {}}), "activity"),
    ] {
        assert_eq!(acp.kind(&frame), kind, "{frame}");
    }
}

#[test]
fn the_same_input_gives_the_same_output() {
    let run = || {
        let mut acp = Acp::new(options());
        let mut trace = acp.open();
        let first = trace[0].clone();
        trace.extend(feed(&mut acp, answer(&first, initialized(true))));
        let request = trace.last().unwrap()["write"].clone();
        trace.extend(feed(&mut acp, answer(&request, json!({"sessionId": "s1"}))));
        let prompt = submit(&mut acp, "t1", "one");
        trace.push(prompt.clone());
        trace.extend(feed(&mut acp, update("s1", chunk("hi"))));
        trace.extend(feed(&mut acp, answer(&prompt, json!({"stopReason": "end_turn"}))));
        trace
    };
    assert_eq!(run(), run());
}

// ---- a real stdio conversation

mod peer {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::{atomic::{AtomicU64, Ordering}, mpsc::{channel, Receiver}};
    use std::time::Duration;

    const FAKE: &str = include_str!("../../team-agent/tests/fixtures/m52/fake_acp.py");

    pub struct Root(pub PathBuf);
    impl Root {
        pub fn new(script: Value) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let name = format!("m52-acp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
            let root = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("peer.py"), FAKE).unwrap();
            std::fs::write(root.join("acp.json"), script.to_string()).unwrap();
            Self(root)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub struct Talk {
        child: Child,
        input: Option<ChildStdin>,
        frames: Receiver<Value>,
        pub acp: Acp,
    }
    impl Talk {
        pub fn open(root: &Path, options: Options) -> Self {
            let mut child = Command::new("python3").arg("-I").arg(root.join("peer.py"))
                .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().expect("python3 for the scripted peer");
            let output = BufReader::new(child.stdout.take().unwrap());
            let (sender, frames) = channel();
            std::thread::spawn(move || {
                for line in output.lines().map_while(Result::ok) {
                    if sender.send(serde_json::from_str(&line).unwrap()).is_err() {
                        break;
                    }
                }
            });
            let input = child.stdin.take();
            let mut talk = Self { child, input, frames, acp: Acp::new(options) };
            for frame in talk.acp.open() {
                talk.write(&frame);
            }
            talk
        }
        pub fn write(&mut self, frame: &Value) {
            writeln!(self.input.as_mut().unwrap(), "{frame}").unwrap();
        }
        /// Relay frames until an event with this key; returns every event seen.
        pub fn until(&mut self, key: &str) -> Vec<Value> {
            let mut seen = Vec::new();
            while !seen.iter().any(|event: &Value| event.get(key).is_some()) {
                let frame = self.frames.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("no {key}: {seen:?}"));
                for event in feed(&mut self.acp, frame) {
                    if let Some(frame) = event.get("write") {
                        self.write(&frame.clone());
                    }
                    seen.push(event);
                }
            }
            seen
        }
        pub fn prompt(&mut self, token: &str, text: &str) {
            let frame = submit(&mut self.acp, token, text);
            self.write(&frame);
        }
        pub fn close(mut self) {
            self.input.take();
            assert!(self.child.wait().unwrap().success(), "the peer leaves on closed input");
        }
    }
    impl Drop for Talk {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn a_conversation_with_a_scripted_peer_refuses_permission_and_then_continues() {
    let options_offered = json!([{"optionId": "y", "name": "yes", "kind": "allow_once"},
                                 {"optionId": "n", "name": "no", "kind": "reject_once"}]);
    let root = peer::Root::new(json!({"turns": [[{"permission": options_offered}],
        [{"request": {"method": "fs/read_text_file"}}, {"update": chunk("done")}, {"stop": "end_turn"}]]}));
    let mut talk = peer::Talk::open(&root.0, Options { cwd: root.0.clone(), mcp_servers: vec![], ..options() });
    let opened = talk.until("ready");
    assert_eq!(opened.last().unwrap()["model"], "m1", "{opened:?}");
    talk.prompt("t1", "one");
    let events = talk.until("finished");
    assert_eq!(events.last(), Some(&done("t1", "cancelled")), "{events:?}");
    talk.prompt("t2", "two");
    let events = talk.until("finished");
    assert_eq!(events.last(), Some(&done("t2", "end_turn")), "{events:?}");
    assert_eq!(events.iter().filter(|e| e.get("accepted").is_some()).count(), 1, "{events:?}");
    talk.close();
}

#[test]
fn a_second_process_resumes_the_session_without_accepting_its_history() {
    let root = peer::Root::new(json!({}));
    let here = || Options { cwd: root.0.clone(), mcp_servers: vec![], ..options() };
    let mut talk = peer::Talk::open(&root.0, here());
    let session = talk.until("ready").last().unwrap()["ready"].as_str().unwrap().to_string();
    talk.prompt("t1", "one");
    talk.until("finished");
    talk.close();
    let mut talk = peer::Talk::open(&root.0, Options { resume: Some(session.clone()), ..here() });
    let events = talk.until("ready");
    assert_eq!(events.last().unwrap()["ready"], session.as_str());
    assert!(events.iter().all(|e| e.get("accepted").is_none()), "{events:?}");
    talk.prompt("t2", "two");
    let events = talk.until("finished");
    assert_eq!(events, [json!({"accepted": "t2"}), done("t2", "end_turn")]);
    talk.close();
}
