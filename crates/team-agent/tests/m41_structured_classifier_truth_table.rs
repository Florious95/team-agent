//! M41 F3 · truth table for the structured-seat classifiers (characterization: green on base,
//! and it must stay green through the exact-ID relay-worker refactor).
//!
//! `structured::managed(row)` and `Directory::requires_structured(agent)` are crate-private. Their
//! published effect is the delivery gate: an operator send to a structured seat goes to its relay
//! and, with no relay running, is stored with `<route>: missing generation or recipient not
//! running`; any other seat takes the terminal path. No tmux or provider program is on PATH, so
//! nothing is ever delivered. Rows cover the M36 (Pi RPC), M39 (Codex app-server, process host,
//! external pairing) and M40 (nested) shapes, missing and corrupted markers, and plain TUI rows.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::{json, Value};
use std::{fs, process::Command};
use temp_workspace::TempWorkspace;

const RELAY_UNAVAILABLE: &str = ": missing generation or recipient not running";

/// The structured route a framed operator send to `recipient` takes; None for the terminal path.
fn gate(team: Value, recipient: &str) -> Option<String> {
    let ws = TempWorkspace::new("m41", "gate");
    let bin = ws.join("empty-bin");
    fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    fs::create_dir(&bin).unwrap();
    let state = json!({"active_team_key": "current", "teams": {"current": team}});
    fs::write(ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", ws.path())
        .env("PATH", &bin)
        .env("TMPDIR", ws.path())
        .env("TEAM_AGENT_TEST_TMP", ws.path())
        .current_dir(ws.path())
        .args(["send", "--team", "current", "--detail", "--json", recipient, "m41 truth table"])
        .output()
        .unwrap();
    let receipt: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{recipient}: {}", String::from_utf8_lossy(&out.stderr)));
    // Stored but never delivered: proves the send reached the gate instead of an earlier refusal.
    assert!(receipt["stored"] == true && receipt["live"] == false, "{recipient}: {receipt}");
    let error = receipt["delivery_error"].as_str().unwrap_or_else(|| panic!("{receipt}"));
    error.strip_suffix(RELAY_UNAVAILABLE).map(str::to_owned)
}

fn merge(mut base: Value, fields: Value) -> Value {
    base.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    base
}

fn team(agents: Value, receiver: Value, owner: Value) -> Value {
    json!({"team_key": "current", "team_id": "current", "status": "running",
           "tmux_socket": "/nonexistent/m41.sock", "session_name": "team-current", "agents": agents,
           "leader_receiver": receiver, "team_owner": owner})
}

fn worker(fields: Value) -> Value {
    let row = json!({"provider": "claude", "status": "running", "window": "echo", "pane_id": "%3",
                     "pane_pid": 99_999_999});
    team(json!({"echo": merge(row, fields)}), Value::Null, Value::Null)
}

fn receiver(fields: Value) -> Value {
    merge(json!({"status": "attached", "mode": "direct_tmux", "pane_id": "%0", "pane_pid": 99_999_999,
                 "tmux_socket": "/nonexistent/m41.sock", "owner_epoch": 1, "leader_session_uuid": "m41",
                 "pi_rpc_team": "current"}), fields)
}

fn leader(receiver: Value, owner: Value) -> Value {
    team(json!({"echo": {"provider": "claude", "status": "running", "window": "echo", "pane_id": "%3",
                         "pane_pid": 99_999_999}}), receiver, owner)
}

fn marker() -> Value {
    json!({"v": 1, "generation": "m41", "socket": "/nonexistent/m41.rpc"})
}

fn check(rows: Vec<(&str, Value, &str, Option<&str>)>) {
    let mismatches: Vec<String> = rows.into_iter().filter_map(|(name, team, recipient, expected)| {
        let actual = gate(team, recipient);
        (actual.as_deref() != expected).then(|| format!("{name}: expected {expected:?}, got {actual:?}"))
    }).collect();
    assert!(mismatches.is_empty(), "classifier drift:\n{}", mismatches.join("\n"));
}

#[test]
fn worker_rows_select_the_structured_route_exactly_when_a_channel_is_declared() {
    let m = marker();
    check(vec![
        ("claude TUI", worker(json!({})), "echo", None),
        ("pi TUI", worker(json!({"provider": "pi"})), "echo", None),
        ("pi TUI with TUI cli_args", worker(json!({"provider": "pi", "cli_args": ["--offline"]})), "echo", None),
        ("codex TUI", worker(json!({"provider": "codex"})), "echo", None),
        ("M36 pi RPC worker", worker(json!({"provider": "pi", "cli_args": ["--mode", "rpc"], "pi_rpc": m})),
         "echo", Some("pi_rpc")),
        ("M36 pi RPC worker, marker missing", worker(json!({"provider": "pi", "cli_args": ["--mode", "rpc"]})),
         "echo", Some("pi_rpc")),
        ("M36 pi RPC worker, marker null", worker(json!({"provider": "pi", "pi_rpc": null})), "echo", Some("pi_rpc")),
        ("pi, invalid cli_args fail closed", worker(json!({"provider": "pi", "cli_args": ["--mode", "json"]})),
         "echo", Some("pi_rpc")),
        ("non-pi cli_args never select Pi RPC", worker(json!({"cli_args": ["--mode", "rpc"]})), "echo", None),
        ("contract seat with cli_args stays a TUI", worker(json!({"provider": "agy", "contract_provider": "agy_tui",
            "contract_instance": "m41", "cli_args": ["--mode", "rpc"]})), "echo", None),
        ("M39 codex app-server seat", worker(json!({"provider": "codex_app_server",
            "contract_provider": "codex_app_server", "contract_instance": "m41"})), "echo", Some("codex_app_server")),
        ("contract_provider alone", worker(json!({"provider": "codex", "contract_provider": "codex_app_server"})),
         "echo", Some("codex_app_server")),
        ("codex app-server marker alone", worker(json!({"provider": "codex", "codex_app_server": m})),
         "echo", Some("codex_app_server")),
        ("codex app-server marker null", worker(json!({"provider": "codex", "codex_app_server": null})),
         "echo", Some("codex_app_server")),
        ("kiro contract seat", worker(json!({"provider": "kiro", "contract_provider": "kiro",
            "contract_instance": "m41"})), "echo", None),
    ]);
}

#[test]
fn leader_rows_cover_tmux_process_external_and_nested_structured_leaders() {
    let m = marker();
    let nested = json!({"team": "top", "agent": "worker-a"});
    let borrowed = json!({"mode": "structured", "transport_kind": "structured", "nested_worker": nested});
    let process = json!({"host": "process", "mode": "structured", "transport_kind": "structured",
                         "pane_id": null, "tmux_socket": null});
    let external = json!({"host": "external", "mode": "external_conversation", "pane_id": null,
                          "tmux_socket": null, "external": {"session": "m41", "remote": "unix:///nonexistent"}});
    let owner = |fields: Value| merge(json!({"pane_id": "%0", "owner_epoch": 1, "leader_session_uuid": "m41"}), fields);
    let pi = json!({"provider": "pi", "pi_rpc_mode": true, "pi_rpc": m});
    let codex = json!({"provider": "codex", "codex_app_server": m});
    check(vec![
        ("no leader", leader(Value::Null, Value::Null), "leader", None),
        ("claude TUI leader", leader(receiver(json!({"provider": "claude"})), Value::Null), "leader", None),
        ("pi TUI leader", leader(receiver(json!({"provider": "pi"})), Value::Null), "leader", None),
        ("codex TUI leader", leader(receiver(json!({"provider": "codex"})), Value::Null), "leader", None),
        ("released TUI owner", leader(Value::Null, owner(json!({"provider": "claude"}))), "leader", None),
        ("M36 pi RPC tmux leader", leader(receiver(pi.clone()), Value::Null), "leader", Some("pi_rpc")),
        ("pi RPC leader, only pi_rpc_mode", leader(receiver(json!({"provider": "pi", "pi_rpc_mode": true})),
         Value::Null), "leader", Some("pi_rpc")),
        ("M39 codex app-server tmux leader", leader(receiver(codex.clone()), Value::Null), "leader",
         Some("codex_app_server")),
        ("codex tmux leader, marker null", leader(receiver(json!({"provider": "codex", "codex_app_server": null})),
         Value::Null), "leader", Some("codex_app_server")),
        ("provider/marker mismatch stays structured",
         leader(receiver(json!({"provider": "pi", "codex_app_server": m})), Value::Null), "leader", Some("pi_rpc")),
        ("M39 pi process host", leader(receiver(merge(pi.clone(), process.clone())), Value::Null), "leader",
         Some("pi_rpc")),
        ("M39 codex process host", leader(receiver(merge(codex.clone(), process.clone())), Value::Null), "leader",
         Some("codex_app_server")),
        ("process host, marker missing", leader(receiver(merge(json!({"provider": "codex"}), process)),
         Value::Null), "leader", Some("codex_app_server")),
        ("M39 codex external pairing", leader(receiver(merge(json!({"provider": "codex"}), external.clone())),
         Value::Null), "leader", Some("codex_queue")),
        ("M39 pi external pairing", leader(receiver(merge(json!({"provider": "pi"}), external)), Value::Null),
         "leader", Some("pi_bridge")),
        ("M40 nested pi child", leader(receiver(merge(pi, borrowed.clone())), Value::Null), "leader",
         Some("pi_rpc")),
        ("M40 nested codex child", leader(receiver(merge(codex, borrowed.clone())), Value::Null), "leader",
         Some("codex_app_server")),
        ("M40 nested child, marker missing", leader(receiver(merge(json!({"provider": "pi"}), borrowed)),
         Value::Null), "leader", Some("pi_rpc")),
        ("M40 released nested child (owner only)",
         leader(Value::Null, owner(json!({"provider": "pi", "nested_worker": nested}))), "leader", Some("pi_rpc")),
    ]);
}

/// M52 rows: each new worker id owns a relay by its exact spelling. The route is the id itself and
/// the marker lives in the field of that name; a foreign marker never changes the route.
#[test]
fn the_three_m52_worker_ids_route_to_their_own_relay_by_exact_id() {
    use team_agent_contract::providers::owned_relay_worker;
    let m = marker();
    let mut rows: Vec<(String, Value, Option<&str>)> = Vec::new();
    for id in ["grok_acp", "cursor_acp", "claude_stream"] {
        assert!(owned_relay_worker(id), "{id} owns a relay");
        let seat = json!({"provider": id, "contract_provider": id, "contract_instance": "m41"});
        rows.push((format!("{id} seat, marker missing"), worker(seat.clone()), Some(id)));
        rows.push((format!("{id} seat, own marker"), worker(merge(seat.clone(), json!({id: m}))), Some(id)));
        rows.push((format!("{id} seat, null marker"), worker(merge(seat.clone(), json!({id: null}))), Some(id)));
        rows.push((format!("{id} seat, foreign marker"), worker(merge(seat, json!({"codex_app_server": m}))), Some(id)));
        rows.push((format!("provider {id} alone"), worker(json!({"provider": id})), Some(id)));
        let near = [id.to_uppercase(), id.replace('_', "-"), format!(" {id}"), format!("{id}/"), format!("{id}_tui")];
        for near in near {
            assert!(!owned_relay_worker(&near), "owned_relay_worker({near:?})");
            rows.push((format!("near spelling {near:?}"), worker(json!({"provider": near})), None));
            rows.push((format!("near contract spelling {near:?}"),
                       worker(json!({"provider": "claude", "contract_provider": near})), None));
        }
        rows.push((format!("non-string {id}"), worker(json!({"provider": "claude", "contract_provider": [id]})), None));
    }
    // Speaking a structured protocol somewhere does not make another leaf a relay worker.
    for other in ["grok", "grok_build", "cursor", "cursor-agent", "claude", "claude_tui", "acp"] {
        assert!(!owned_relay_worker(other), "owned_relay_worker({other:?})");
        rows.push((format!("other leaf {other}"),
                   worker(json!({"provider": other, "contract_provider": other, "contract_instance": "m41"})), None));
    }
    check(rows.iter().map(|(name, team, expected)| (name.as_str(), team.clone(), "echo", *expected)).collect());
}

/// Only the exact `codex_app_server` id (as provider or contract provider) selects a relay worker:
/// never another registry id, alias, near spelling or non-string value. The shared predicate
/// must equal the literal comparison it replaced, and the gate must agree with it.
#[test]
fn only_the_exact_codex_app_server_id_selects_a_relay_worker() {
    use team_agent_contract::kiro::KIRO_DESCRIPTOR;
    use team_agent_contract::providers::{agy, claude, codex, cursor, grok_build, owned_relay_worker, pi};
    let descriptors = [&KIRO_DESCRIPTOR, &cursor::CURSOR_DESCRIPTOR, &grok_build::GROK_BUILD_DESCRIPTOR,
                       &codex::CODEX_DESCRIPTOR, &codex::APP_SERVER_DESCRIPTOR, &pi::PI_DESCRIPTOR,
                       &claude::CLAUDE_DESCRIPTOR, &agy::AGY_DESCRIPTOR];
    let mut ids: Vec<Value> = descriptors.iter()
        .flat_map(|d| std::iter::once(d.identity.id).chain(d.identity.aliases.iter().copied()))
        // contract_runtime/registry.rs TRANSITION declaration names, then near spellings.
        .chain(["cursor_agent", "cursor-agent", "agent", "codex", "codex_cli", "codex-cli",
                "CODEX_APP_SERVER", "codex-app-server", " codex_app_server", "codex_app_server/"])
        .map(Value::from)
        .collect();
    assert!(ids.contains(&json!(codex::APP_SERVER)), "the registry lost the relay id");
    for id in ids.iter().filter_map(Value::as_str).chain([""]) {
        assert_eq!(owned_relay_worker(id), id == "codex_app_server", "owned_relay_worker({id:?})");
    }
    ids.extend([json!(7), json!([codex::APP_SERVER]), json!({"id": codex::APP_SERVER})]);
    let mut rows = Vec::new();
    for id in &ids {
        let expected = (id == codex::APP_SERVER).then_some("codex_app_server");
        let label = id.to_string();
        rows.push((format!("provider {label}"), worker(json!({"provider": id})), expected));
        rows.push((format!("codex contract_provider {label}"),
                   worker(json!({"provider": "codex", "contract_provider": id})), expected));
    }
    check(rows.iter().map(|(name, team, expected)| (name.as_str(), team.clone(), "echo", *expected)).collect());
}
