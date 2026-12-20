//! backend:delivery/pi-rpc-inbox — a published RPC seat whose relay is unavailable.
#![cfg(unix)]
#[path = "support/proc_guard.rs"]
mod proc_guard;
#[path = "support/temp_workspace.rs"]
mod temp_workspace;
use serde_json::{json, Value};
use std::{fs, process::Command, time::Duration};
use team_agent::pi_rpc;
use temp_workspace::TempWorkspace;

fn setup() -> (TempWorkspace, pi_rpc::Prepared, proc_guard::FixtureGroup) {
    let ws = TempWorkspace::new("m36", "delivery");
    fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    // Keep the real generation directory alive but never start its relay.
    let publication = pi_rpc::prepare(ws.path(), "current", "echo").unwrap();
    assert!(!publication.marker.generation.is_empty());
    assert!(!publication.marker.socket.exists());
    // The operator CLI must be a sibling, not a descendant of the registered carrier.
    let carrier = proc_guard::FixtureGroup::presence(ws.path(), Duration::from_secs(30));
    let pid = carrier.id();
    let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
    let state = json!({"active_team_key":"current","teams":{"current":{
        "team_key":"current","team_id":"current","status":"running","tmux_socket":ws.join("dead"),
        "session_name":"team-current","agents":{"echo":{"provider":"pi","status":"running",
        "window":"echo","pane_id":"%3","pane_pid":pid,"pane_birth_identity":birth,
        "station_instance_id":"instance-3","cli_args":["--mode","rpc"],"pi_rpc":publication.marker}}}}});
    fs::write(ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    (ws, publication, carrier)
}

fn send(ws: &TempWorkspace, publication: &pi_rpc::Prepared, args: &[&str]) -> Value {
    // prepare() publishes under <canonical temp root>/<generation directory>/rpc.
    let tmp = publication.marker.socket.ancestors().nth(2).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", ws.path())
        .env("PATH", "/usr/bin:/bin")
        .env("TEAM_AGENT_TEST_TMP", tmp)
        .env("TMPDIR", tmp)
        .current_dir(ws.path())
        .args(["send", "--team", "current", "--detail", "--json"])
        .args(args)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn records(ws: &TempWorkspace) -> Vec<Value> {
    let path = ws.join(".team/inbox/current/echo/00000001.jsonl");
    if !path.exists() {
        return vec![];
    }
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

#[test]
fn bare_is_rejected_before_inbox_append_even_when_relay_is_missing() {
    let (ws, publication, _carrier) = setup();
    let response = send(&ws, &publication, &["--bare", "echo", "never enqueue"]);
    assert_eq!(response["ok"], false);
    assert_ne!(response["stored"], true, "{response}");
    assert!(records(&ws).is_empty());
}

#[test]
fn unreachable_relay_preserves_full_record_and_same_id_without_editor_fallback() {
    let (ws, publication, _carrier) = setup();
    let body = "结合".repeat(11000);
    let args = ["--message-id", "fixed", "echo", &body];
    let first = send(&ws, &publication, &args);
    assert_eq!(first["stored"], true);
    assert_eq!(first["live"], false);
    assert_eq!(first["submission"], "not_attempted");
    let error = first["delivery_error"].as_str().unwrap();
    assert!(!error.is_empty() && !error.contains("editor"), "{error}");
    let again = send(&ws, &publication, &args);
    assert_eq!(again["duplicate"], true);
    assert_eq!(again["live"], false);
    assert_eq!(again["record_ref"], first["record_ref"]);
    let log = records(&ws);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["checksum"], first["record_ref"]["checksum"]);
    let record = &log[0]["data"];
    assert_eq!(record["message_id"], "fixed");
    assert_eq!(record["content"], body);
    assert_eq!(
        record["provenance"]["pi_rpc"]["generation"],
        publication.marker.generation
    );
}

#[test]
fn mailbox_only_never_mints_a_push_reference() {
    let (ws, publication, _carrier) = setup();
    let receipt = send(&ws, &publication, &["--mailbox", "echo", "retain only"]);
    assert_eq!(receipt["stored"], true);
    assert_eq!(receipt["live"], false);
    let log = records(&ws);
    assert_eq!(log.len(), 1);
    assert!(log[0]["data"]["provenance"].get("pi_rpc").is_none());
}
