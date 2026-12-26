//! M52 · the `cursor_acp` leaf at the public contract API: exact name, descriptor, native command
//! line and the ACP opening it chooses (backend:host-contract/cursor-acp-worker).
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
use team_agent_contract::contract::{descriptor::*, types::Support};
use team_agent_contract::providers::{owned_relay_worker, structured_leaf, Launch, ModelVerification, Session, Tools};
use team_agent_contract::structured::{Dialect, Event};

const ID: &str = "cursor_acp";
const ROLE: &str = "M52 role text";

fn descriptor() -> &'static ProviderDescriptor {
    &structured_leaf(ID).expect("registered").descriptor
}

fn launch() -> &'static Launch {
    match &structured_leaf(ID).expect("registered").launch {
        Support::Supported(launch) => launch,
        Support::Unverified(reason) | Support::Unsupported(reason) => panic!("{ID} cannot launch: {}", reason.message),
    }
}

fn session(bypass: bool, resume: Option<&str>) -> Session {
    Session {
        cwd: "/work/project".into(),
        tools: Tools {
            executable: PathBuf::from("/opt/tools/team-tool"),
            arguments: vec!["mcp".into()],
            environment: BTreeMap::from([("M52_SEAT".into(), "w".into())]),
        },
        model: "model-x".into(),
        effort: None,
        prompt: ROLE.into(),
        bypass,
        resume: resume.map(Into::into),
        arguments: vec![],
    }
}

fn write(event: Event) -> Value {
    match event {
        Event::Write(frame) => frame,
        _ => panic!("expected a frame to write"),
    }
}

/// Answer initialize, then return the session request.
fn opening(dialect: &mut dyn Dialect) -> Value {
    let mut frames = dialect.open();
    assert_eq!(frames.len(), 1, "{frames:?}");
    let first = frames.remove(0);
    assert_eq!(first["method"], "initialize");
    let result = json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}, "authMethods": [{"id": "cursor_login"}]});
    let mut events = dialect.receive(&json!({"jsonrpc": "2.0", "id": first["id"], "result": result})).unwrap();
    assert_eq!(events.len(), 1, "one session request and no login");
    write(events.remove(0))
}

fn first_prompts(session: &Session) -> (Value, Vec<String>) {
    let mut dialect = (launch().dialect)(session).unwrap();
    let request = opening(dialect.as_mut());
    let ready = json!({"jsonrpc": "2.0", "id": request["id"], "result": {"sessionId": "s1"}});
    assert!(matches!(dialect.receive(&ready).unwrap().as_slice(), [Event::Ready { .. }]));
    let mut texts = vec![];
    for text in ["one", "two"] {
        let frames = dialect.submit(text, text).unwrap();
        assert_eq!(frames.len(), 1);
        texts.push(frames[0]["params"]["prompt"][0]["text"].as_str().unwrap().to_owned());
        dialect.receive(&json!({"jsonrpc": "2.0", "id": frames[0]["id"], "result": {"stopReason": "end_turn"}})).unwrap();
    }
    (request, texts)
}

#[test]
fn only_the_exact_name_is_this_worker() {
    assert!(structured_leaf(ID).is_some() && owned_relay_worker(ID));
    for name in ["cursor", "cursor-agent", "cursor_agent", "agent", "cursor-acp", "Cursor_Acp", "cursor_acp "] {
        assert!(structured_leaf(name).is_none(), "{name:?}");
    }
    assert_eq!(descriptor().identity.aliases, &[] as &[&str]);
}

#[test]
fn the_descriptor_declares_a_subscription_worker_run_as_cursor_agent() {
    let d = descriptor();
    assert_eq!((d.identity.id, d.identity.binary), (ID, "cursor-agent"));
    assert!(!d.identity.leader.is_supported(), "no leader on this route");
    assert!(d.auth.subscription.is_supported());
    assert!(!d.auth.official_api.is_supported() && !d.auth.compatible_api.is_supported());
    assert_eq!(d.model.omitted, OmittedModel::Reject, "a role names its model");
    assert!(d.effort.admission.iter().all(|a| matches!(a, EffortAdmission::Reject(_))));
    assert!(!d.effort.inherit_team_default);
    assert!(d.session.resume.is_supported());
    launch();
}

#[test]
fn the_command_line_is_model_optional_force_and_acp() {
    for resume in [None, Some("old")] {
        for (bypass, expected) in [
            (false, vec!["--model", "model-x", "acp"]),
            (true, vec!["--model", "model-x", "--force", "acp"]),
        ] {
            let Ok(native) = (launch().invocation)(&session(bypass, resume)) else { panic!("refused") };
            assert_eq!(native.arguments, expected, "resume {resume:?}");
            for key in ["CURSOR_API_KEY", "CURSOR_API_ENDPOINT"] {
                assert!(native.environment.remove.contains(key), "{key}");
                assert!(!native.environment.set.contains_key(key), "{key}");
            }
        }
    }
}

#[test]
fn a_new_session_gets_the_team_tools_and_the_role_once() {
    let (request, prompts) = first_prompts(&session(false, None));
    assert_eq!(request["method"], "session/new");
    assert_eq!(request["params"]["cwd"], "/work/project");
    let servers = request["params"]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(servers[0]["command"], "/opt/tools/team-tool");
    assert_eq!(servers[0]["args"], json!(["mcp"]));
    assert_eq!(servers[0]["env"], json!([{"name": "M52_SEAT", "value": "w"}]));
    assert!(prompts[0].find(ROLE).unwrap() < prompts[0].find("one").unwrap(), "{prompts:?}");
    assert!(!prompts[1].contains(ROLE), "{prompts:?}");
}

#[test]
fn a_resumed_session_is_loaded_by_id_without_the_role() {
    let (request, prompts) = first_prompts(&session(false, Some("old")));
    assert_eq!(request["method"], "session/load");
    assert_eq!(request["params"]["sessionId"], "old");
    assert_eq!(request["params"]["mcpServers"].as_array().unwrap().len(), 1);
    assert!(prompts.iter().all(|p| !p.contains(ROLE)), "{prompts:?}");
}

#[test]
fn a_reported_model_must_match_and_stopping_is_bounded() {
    let accept = launch().accept_model;
    assert!(matches!(accept("model-x", Some("model-x")), Ok(ModelVerification::Verified)));
    assert!(matches!(accept("model-x", None), Ok(ModelVerification::Unverified)));
    assert!(accept("model-x", Some("model-y")).is_err());
    assert!(launch().eof_grace > Duration::ZERO && launch().eof_grace <= Duration::from_secs(10));
}
