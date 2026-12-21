//! M41 F2 · status (snapshot) site: a nested child leader advertises no standalone attach (RED).
//!
//! A worker that leads its own sub-team lends that sub-team its relay (`nested_worker`); the
//! parent owns the channel, and `structured attach` refuses a borrowed one. The team status read
//! model (`leader_attach_command`, also the MCP `get_team_status` payload) must therefore not offer
//! `structured attach` or `pi-rpc attach` for the child's leader, while an owned structured leader
//! (tmux or process host) keeps its own attach command and an external pairing still has none.
//! The live `locate` and `leaders` sites are covered by the offline `nested_rpc` `hints` case.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::{json, Value};
use temp_workspace::TempWorkspace;

fn leader_attach_command(receiver: Value) -> Value {
    let ws = TempWorkspace::new("m41", "hint");
    std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    let team = json!({"team_key": "sub", "team_id": "sub", "status": "running", "parent_team_key": "top",
                      "tmux_socket": ws.join("absent.sock"), "session_name": "team-sub", "agents": {},
                      "leader_receiver": receiver});
    let mut state = team.clone();
    state["active_team_key"] = json!("sub");
    state["teams"] = json!({"sub": team});
    std::fs::write(ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let status = team_agent::cli::status_port::status_scoped(ws.path(), &state, Some("sub"), false, true)
        .expect("status");
    status["leader_attach_command"].clone()
}

fn structured(fields: Value) -> Value {
    let mut row = json!({"status": "attached", "mode": "direct_tmux", "pane_id": "%1", "pane_pid": 99_999_999,
                         "tmux_socket": "/nonexistent/m41.sock", "owner_epoch": 1, "leader_session_uuid": "m41",
                         "nonce": "n", "binding_nonce": "n", "pi_rpc_team": "sub"});
    row.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    row
}

fn pi() -> Value {
    json!({"provider": "pi", "pi_rpc_mode": true, "pi_rpc": {"v": 1, "generation": "g", "socket": "/nonexistent/rpc"}})
}

fn codex() -> Value {
    json!({"provider": "codex", "codex_app_server": {"v": 1, "generation": "g", "socket": "/nonexistent/rpc"}})
}

fn borrowed(mut channel: Value) -> Value {
    for (key, value) in [("mode", json!("structured")), ("transport_kind", json!("structured")),
                         ("nested_worker", json!({"team": "top", "agent": "worker-a"}))] {
        channel[key] = value;
    }
    structured(channel)
}

#[test]
fn a_nested_child_leader_status_offers_no_attach_to_its_borrowed_channel() {
    for (name, receiver) in [("pi", borrowed(pi())), ("codex", borrowed(codex()))] {
        let hint = leader_attach_command(receiver).to_string();
        assert!(!hint.contains("structured attach") && !hint.contains("pi-rpc attach"),
                "nested {name} child: `structured attach` refuses a borrowed channel, yet status offers {hint}");
    }
}

#[test]
fn owned_structured_leaders_keep_their_attach_and_pairings_have_none() {
    let mut process = pi();
    for (key, value) in [("host", json!("process")), ("mode", json!("structured")), ("pane_id", Value::Null)] {
        process[key] = value;
    }
    for (name, receiver) in [("pi tmux", structured(pi())), ("codex tmux", structured(codex())),
                             ("pi process host", structured(process))] {
        let hint = leader_attach_command(receiver);
        assert!(hint.as_str().is_some_and(|h| h.contains("structured attach leader")), "{name}: {hint}");
    }
    let external = structured(json!({"provider": "codex", "host": "external", "mode": "external_conversation"}));
    assert_eq!(leader_attach_command(external), Value::Null);
}
