//! A-35 RED/green contract for the public claim-leader confirm gate.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output};

fn claim(hermetic: &HermeticTestEnv, ws: &Path, confirm: bool) -> Output {
    let mut args = vec![
        "claim-leader",
        "--workspace",
        ws.to_str().unwrap(),
        "--team",
        "current",
        "--json",
    ];
    if confirm {
        args.push("--confirm");
    }
    hermetic.run_cli(ws, &args)
}

#[test]
fn live_owner_without_confirm_is_refused() {
    let hermetic = HermeticTestEnv::for_subprocess_with_leader("a35-live-owner");
    let ws = hermetic.workspace("claim");
    seed_owner(&hermetic, &ws, true);

    let output = claim(&hermetic, &ws, false);
    assert_eq!(output.status.code(), Some(1));
    let value = json_output(&output);
    assert_eq!(value["status"], json!("refused"), "value={value}");
    assert_eq!(
        value["reason"],
        json!("force_confirm_required"),
        "value={value}"
    );
    let confirmed = claim(&hermetic, &ws, true);
    let receipt = json_output(&confirmed);
    assert!(confirmed.status.success(), "{receipt}");
    let events = std::fs::read_to_string(ws.join(".team/logs/events.jsonl")).unwrap();
    assert_ne!(receipt["reason"], "previous_owner_pane_dead", "live owner was replaced: {receipt}");
    assert_eq!(receipt["reason"], "confirmed_takeover", "{receipt}");
    assert!(!events.contains("owner.adopted_on_restart"), "a live replacement was reported as dead adoption");
}

#[test]
fn dead_owner_without_confirm_is_reclaimed() {
    let hermetic = HermeticTestEnv::for_subprocess_with_leader("a35-dead-owner");
    let ws = hermetic.workspace("claim");
    seed_owner(&hermetic, &ws, false);

    let output = claim(&hermetic, &ws, false);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    let value = json_output(&output);
    assert_eq!(value["ok"], json!(true), "value={value}");
    assert_eq!(value["status"], json!("claimed"), "value={value}");
    assert_eq!(value["reason"], "previous_owner_pane_dead", "{value}");
}

fn seed_owner(hermetic: &HermeticTestEnv, ws: &Path, live: bool) {
    let tmux = |args: &[&str]| {
        let mut command = Command::new(hermetic::fixture_tmux_binary());
        hermetic.configure_command(&mut command);
        let output = command.args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let owner_pane = tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-c",
        ws.to_str().unwrap(),
        "sleep",
        "60",
    ]);
    let socket = tmux(&["display-message", "-p", "-t", &owner_pane, "#{socket_path}"]);
    if !live {
        tmux(&["kill-pane", "-t", &owner_pane]);
    }
    team_agent::state::persist::save_runtime_state(
        ws,
        &json!({
            "active_team_key": "current",
            "tmux_socket": socket,
            "session_name": "team-current",
            "team_dir": ws.to_string_lossy().to_string(),
            "team_owner": {"pane_id": owner_pane, "owner_epoch": 2, "leader_session_uuid": "owner"},
            "leader_receiver": {"pane_id": owner_pane, "owner_epoch": 2, "leader_session_uuid": "owner"},
            "teams": {"current": {
                "status": "alive",
                "tmux_socket": socket,
                "session_name": "team-current",
                "team_dir": ws.to_string_lossy().to_string(),
                "team_owner": {"pane_id": owner_pane, "owner_epoch": 2, "leader_session_uuid": "owner"},
                "leader_receiver": {"pane_id": owner_pane, "owner_epoch": 2, "leader_session_uuid": "owner"},
                "agents": {}
            }}
        }),
    )
    .unwrap();
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "claim-leader output must be JSON: {error}; stdout={}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}
