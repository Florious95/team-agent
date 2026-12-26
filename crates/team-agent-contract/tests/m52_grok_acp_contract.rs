//! M52 · the `grok_acp` leaf through the contract crate's public API (backend:host-contract/grok-acp-worker).
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};
use team_agent_contract::{
    contract::{descriptor::*, hooks::ReadBounds, types::ContractError},
    host::command::PublicCommand,
    providers::{structured_leaf, Installation, Launch, ModelVerification, Session, StructuredLeaf, Tools},
    structured::{Dialect, Event},
};

fn leaf() -> &'static StructuredLeaf {
    structured_leaf("grok_acp").expect("grok_acp is registered")
}

fn launch() -> &'static Launch {
    leaf().launch.require("launch").expect("grok_acp can launch")
}

fn session(bypass: bool, effort: Option<&str>, resume: Option<&str>) -> Session {
    Session {
        cwd: "/work/space".into(),
        tools: Tools {
            executable: "/opt/team-agent".into(),
            arguments: vec!["contract-mcp".into(), "--seat".into(), "w".into()],
            environment: BTreeMap::from([("TEAM_KEY".into(), "v".into())]),
        },
        model: "m1".into(),
        effort: effort.map(Into::into),
        prompt: "STANDING DUTY".into(),
        bypass,
        resume: resume.map(Into::into),
        arguments: vec![],
    }
}

/// Every frame the events ask to write.
fn writes(events: Vec<Event>) -> Vec<Value> {
    events.into_iter().filter_map(|e| match e { Event::Write(frame) => Some(frame), _ => None }).collect()
}

/// Opens the session up to the request that creates or loads it.
fn open(session: &Session) -> (Box<dyn Dialect>, Value) {
    let mut dialect = (launch().dialect)(session).unwrap();
    let first = dialect.open();
    assert_eq!(first[0]["method"], "initialize");
    let events = dialect.receive(&json!({"jsonrpc": "2.0", "id": first[0]["id"],
        "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}})).unwrap();
    let request = writes(events).pop().expect("a session request");
    (dialect, request)
}

#[test]
fn only_the_exact_name_selects_it() {
    for id in ["grok", "grok_build", "grok-acp", "Grok_ACP", "grok_acp ", "acp"] {
        assert!(structured_leaf(id).is_none(), "{id:?}");
    }
}

#[test]
fn the_leaf_declares_a_worker_that_can_launch_and_nothing_about_leading() {
    let d = &leaf().descriptor;
    assert_eq!((d.identity.id, d.identity.binary), ("grok_acp", "grok"));
    assert!(d.identity.aliases.is_empty());
    assert!(leaf().launch.is_supported(), "launch");
    assert!(d.auth.subscription.is_supported(), "the user's own login");
    assert!(d.session.resume.is_supported(), "resume");
    assert!(!d.identity.leader.is_supported(), "leading is not verified");
    assert_eq!(d.model.omitted, OmittedModel::Reject);
    assert!(!d.effort.inherit_team_default);
}

#[test]
fn the_native_arguments_state_both_permission_choices() {
    let ask = ["--permission-mode", "default", "--allow", "MCPTool(team_orchestrator__*)"];
    let agent = ["agent", "--no-leader", "-m", "m1"];
    let effort = ["--reasoning-effort", "high"];
    for (bypass, level, expected) in [
        (false, None, [&ask[..], &agent, &["stdio"]].concat()),
        (false, Some("high"), [&ask[..], &agent, &effort, &["stdio"]].concat()),
        (true, None, [&agent[..], &["--always-approve", "stdio"]].concat()),
        (true, Some("high"), [&agent[..], &effort, &["--always-approve", "stdio"]].concat()),
    ] {
        let invocation = (launch().invocation)(&session(bypass, level, None)).unwrap();
        assert_eq!(invocation.arguments, expected, "bypass={bypass} effort={level:?}");
        let env = &invocation.environment;
        for key in ["XAI_API_KEY", "GROK_API_KEY"] {
            assert!(env.remove.contains(key), "{key} is kept");
        }
        assert!(!env.remove.contains("GROK_HOME") && !env.set.contains_key("GROK_HOME"), "GROK_HOME is the user's");
        assert_eq!(env.set.get("GROK_DISABLE_AUTOUPDATER").and_then(|v| v.to_str()), Some("1"));
    }
}

#[test]
fn new_and_loaded_sessions_both_carry_the_team_tools_and_rules() {
    for (resume, method) in [(None, "session/new"), (Some("s-1"), "session/load")] {
        let (_, request) = open(&session(true, None, resume));
        assert_eq!(request["method"], method);
        let params = &request["params"];
        assert_eq!(params.get("sessionId").and_then(Value::as_str), resume);
        assert_eq!(params["cwd"], "/work/space");
        assert!(params["_meta"]["rules"].as_str().is_some_and(|rules| rules.contains("STANDING DUTY")), "{params}");
        assert_eq!(params["mcpServers"], json!([{"name": "team_orchestrator", "command": "/opt/team-agent",
            "args": ["contract-mcp", "--seat", "w"], "env": [{"name": "TEAM_KEY", "value": "v"}]}]));
    }
}

#[test]
fn a_running_prompt_id_is_the_only_vendor_receipt() {
    let queue = "_x.ai/queue/changed";
    for (method, params, accepted) in [
        (queue, json!({"sessionId": "s-1", "runningPromptId": "p-1"}), true),
        (queue, json!({"sessionId": "s-1", "runningPromptId": null}), false),
        (queue, json!({"sessionId": "s-1", "runningPromptId": ""}), false),
        (queue, json!({"sessionId": "s-1", "queue": ["p-1"]}), false),
        (queue, json!({"sessionId": "other", "runningPromptId": "p-1"}), false),
        ("_x.ai/session/changed", json!({"sessionId": "s-1", "runningPromptId": "p-1"}), false),
    ] {
        let (mut dialect, request) = open(&session(true, None, None));
        dialect.receive(&json!({"jsonrpc": "2.0", "id": request["id"],
            "result": {"sessionId": "s-1", "models": {"currentModelId": "m1"}}})).unwrap();
        let prompt = dialect.submit("mail", "hello").unwrap();
        assert_eq!(prompt[0]["params"]["prompt"], json!([{"type": "text", "text": "hello"}]), "mail carries mail only");
        let events = dialect.receive(&json!({"jsonrpc": "2.0", "method": method, "params": params})).unwrap();
        let seen = events.iter().any(|e| matches!(e, Event::Accepted { token } if token == "mail"));
        assert_eq!(seen, accepted, "{method} {params}");
    }
}

#[test]
fn the_session_must_report_the_chosen_model() {
    let accept = launch().accept_model;
    assert!(matches!(accept("m1", Some("m1")), Ok(ModelVerification::Verified)));
    for other in [None, Some(""), Some("m2"), Some("m1-fast")] {
        assert!(accept("m1", other).is_err(), "{other:?}");
    }
}

/// A public entry that answers `--version`, ahead of the native file it stands for.
fn discover(name: &str, answer: &str) -> (PathBuf, PublicCommand, Result<Installation, ContractError>) {
    let root = std::env::temp_dir().join(format!("m52-grok-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (first, second) = (root.join("first"), root.join("second"));
    for (dir, body) in [(&first, format!("#!/bin/sh\n[ \"$*\" = --version ] || exit 9\nprintf '%s\\n' '{answer}'\n")), (&second, "native image".into())] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("grok"), body).unwrap();
        fs::set_permissions(dir.join("grok"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths([&first, &second]).unwrap();
    let command = PublicCommand::resolve("grok", &path).unwrap();
    let bounds = ReadBounds { deadline: Duration::from_secs(10), max_output_bytes: 64 * 1024 };
    let found = (launch().discover)(&command, &root, bounds);
    (root, command, found)
}

#[test]
fn any_three_part_grok_version_is_found_through_the_public_command() {
    for (n, answer) in ["grok 2.0.25 (d45bc0d81417, public 1.0.116) [unified]", "grok 0.1.9", "grok 12.34.567 (abc)"].iter().enumerate() {
        let (root, command, found) = discover(&format!("ok{n}"), answer);
        let found = found.unwrap_or_else(|error| panic!("{answer}: {error:?}"));
        assert_eq!(found.launcher.command, "grok");
        assert_eq!(found.launcher.executable, command.entry, "the user's own entry is what runs");
        assert_eq!(found.engine, root.join("second/grok").canonicalize().unwrap());
        assert_eq!(found.catalog.provider.as_str(), "grok_acp");
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn other_version_answers_are_refused() {
    for (n, answer) in ["", "grok", "2.0.25", "grok 2.0", "grok two.zero.one", "2026.12.23-045d656", "codex-cli 0.160.1"].iter().enumerate() {
        let (root, _, found) = discover(&format!("no{n}"), answer);
        assert!(found.is_err(), "{answer:?} was taken for Grok");
        let _ = fs::remove_dir_all(&root);
    }
}
