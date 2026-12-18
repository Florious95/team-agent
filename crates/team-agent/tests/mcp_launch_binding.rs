//! A provider can start its stdio server while the launcher is still waiting
//! for tmux to return the new pane. Exercise both orders with a real carrier.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[path = "support/mcp_sim_harness.rs"]
pub mod mcp_sim_harness;

use hermetic_guard::{fixture_tmux_binary, HermeticTestEnv};
use mcp_sim_harness::McpSimHarness;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::{Duration, Instant};
use team_agent::event_log::EventLog;

const PROVIDER: &str = include_str!("fixtures/early_mcp/provider.py");
const TMUX: &str = include_str!("fixtures/early_mcp/tmux.sh");

enum Launch {
    Published,
    NewTeam,
    Add,
    Restart,
    Rebuild,
}

fn wait_for(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while !path.exists() {
        if let Ok(error) = fs::read_to_string(path.with_file_name("failed")) {
            panic!("provider failed: {error}");
        }
        assert!(Instant::now() < deadline, "missing {}", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn first_contact(launch: Launch) {
    let env = HermeticTestEnv::for_subprocess_with_leader("first");
    let home = env.home();
    let ws = env.workspace("launch");
    symlink(fixture_tmux_binary(), home.join("real-tmux")).unwrap();
    symlink(env!("CARGO_BIN_EXE_team-agent"), home.join("team-agent")).unwrap();
    for (name, script) in [("tmux", TMUX), ("claude", PROVIDER)] {
        let path = home.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = format!("{}:{}", home.display(), std::env::var("PATH").unwrap());
    let run = |args: &[&str]| {
        let args = [args, &["--team", "crew", "--json"]].concat();
        let out = env.run_cli_env(
            &ws,
            &args,
            &[("PATH", &path), ("XDG_CONFIG_HOME", home.to_str().unwrap())],
        );
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    let start = &[
        "start",
        "worker",
        "--provider",
        "claude",
        "--model",
        "claude-haiku-5-5",
    ];
    match launch {
        Launch::Published => fs::write(home.join("defer"), "").unwrap(),
        Launch::NewTeam => (),
        Launch::Add => run(&["start", "anchor", "--provider", "fake", "--model", "fake"]),
        Launch::Restart | Launch::Rebuild => {
            run(start);
            wait_for(&home.join("initial"));
        }
    }
    fs::write(home.join("stale-claims"), "").unwrap();
    fs::write(home.join("armed"), "").unwrap();
    match launch {
        Launch::Restart => run(&["restart", "worker"]),
        Launch::Rebuild => run(&["team", "restart"]),
        _ => run(start),
    }
    if matches!(launch, Launch::Published) {
        fs::remove_file(home.join("defer")).unwrap();
    } else {
        assert!(
            home.join("held").exists(),
            "did not control the spawn reply"
        );
    }
    let state = team_agent::state::persist::load_runtime_state(&ws).unwrap();
    let worker = &state["teams"]["crew"]["agents"]["worker"];
    assert_eq!(worker["status"], "running");
    assert!(worker["pane_pid"].is_number());
    fs::write(home.join("go"), "").unwrap();
    let output = home.join("result");
    wait_for(&output);
    let (pid, init, catalog, frame): (u32, Value, Value, Value) =
        serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let package: Value = serde_json::from_str(include_str!("../../../package.json")).unwrap();
    assert_eq!(package["version"], version);
    assert_eq!(init["result"]["serverInfo"]["version"], version);
    assert_eq!(catalog["result"]["tools"].as_array().unwrap().len(), 3);
    let result = &frame["result"];
    let receipt: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        result["isError"],
        false,
        "listed before publication={}: {receipt}",
        home.join("early").exists()
    );
    let inbox = team_agent::inbox_store::read(&ws, "leader", 10, Some("crew")).unwrap();
    let messages = inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert!(receipt["message_id"].is_string());
    assert_eq!(messages[0]["message_id"], receipt["message_id"]);
    assert_eq!(messages[0]["team"], "crew");
    assert_eq!(messages[0]["sender"], "worker");
    assert_eq!(messages[0]["content"], "first-reply");
    let events = EventLog::new(&ws).tail(0).unwrap();
    let lists: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "mcp.tools_list_response_written")
        .collect();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0]["pid"], pid);
    assert_eq!(lists[0]["agent_id"], "worker");
    assert_eq!(lists[0]["owner_team_id"], "crew");
    assert_eq!(lists[0]["initialize_response_flushed"], true);
}

#[test]
fn first_call_uses_the_seat_even_if_the_service_opens_during_launch() {
    first_contact(Launch::NewTeam);
}

#[test]
fn adding_a_seat_publishes_the_first_connection() {
    first_contact(Launch::Add);
}

#[test]
fn single_restart_publishes_the_new_connection() {
    first_contact(Launch::Restart);
}

#[test]
fn team_restart_publishes_the_replacement_connection() {
    first_contact(Launch::Rebuild);
}

#[test]
fn an_already_published_seat_ignores_inherited_identity_claims() {
    first_contact(Launch::Published);
}

#[test]
fn unbound_or_conflicting_service_cannot_claim_a_later_registration() {
    for (conflict, restore) in [(false, false), (true, false), (false, true), (true, true)] {
        let harness = McpSimHarness::new();
        let ws = harness.workspace_path();
        let path = ws.join(".team/runtime/state.json");
        let original = fs::read(&path).unwrap();
        let mut state: Value = serde_json::from_slice(&original).unwrap();
        if conflict {
            state["teams"]["teamB"]["tmux_socket"] = state["teams"]["teamA"]["tmux_socket"].clone();
            state["teams"]["teamB"]["agents"]["worker_x"] =
                state["teams"]["teamA"]["agents"]["worker_a"].clone();
        } else {
            state["teams"]["teamA"]["agents"]
                .as_object_mut()
                .unwrap()
                .remove("worker_a");
            state["agents"].as_object_mut().unwrap().remove("worker_a");
        }
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let mut server = harness.spawn_mcp_client("worker_a", "teamA");
        // Even before its first business request a completed, unbound handshake
        // may not acquire credentials from a subsequently registered seat.
        if restore {
            fs::write(&path, &original).unwrap();
        }
        for (tool, args) in [
            ("send_message", json!({"to":"leader","content":"forbidden"})),
            ("report_result", json!({"summary":"forbidden"})),
        ] {
            let refused = server.call_tool(tool, args);
            assert!(
                refused.is_error,
                "{conflict}/{restore} {tool}: {}",
                refused.body
            );
            assert_eq!(refused.body["reason"], "mcp.scope_refused");
            assert_eq!(refused.body["expected_agent_id"], "<missing>");
            assert!(!ws.join(".team/inbox").exists());
        }
    }
}
