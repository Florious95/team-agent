//! Any external agent CLI running in a live tmux pane can lead a team through
//! the public `claim-leader` command: no native adapter, no
//! `TEAM_AGENT_LEADER_PROVIDER`. Refusals stay keyed on the pane (outside tmux,
//! not live, a worker's pane, a live leader elsewhere), never on the name of
//! the program running in it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Output;

const TEAM: &str = "current";
const CALLER: &str = "%9";
const OWNER: &str = "%5";

#[test]
fn external_cli_pane_claims_a_vacant_team_and_is_the_leader_delivery_target() {
    let hermetic = HermeticTestEnv::enter("generic-cli-vacant");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));
    let panes = [(CALLER, "antigravity")];

    let claim = claim_leader(&hermetic, &ws, &panes, Some(CALLER), false);
    assert_eq!(claim.status.code(), Some(0), "{}", String::from_utf8_lossy(&claim.stdout));
    let value = json_output(&claim);
    assert_eq!(value["ok"], json!(true), "value={value}");
    assert_eq!(value["status"], json!("claimed"), "value={value}");

    // The recorded provider selects a dialect; the observed command stays honest.
    let team = team_state(&ws);
    assert_eq!(team["leader_receiver"]["pane_id"], json!(CALLER));
    assert_eq!(team["leader_receiver"]["status"], json!("attached"));
    assert_eq!(team["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(team["leader_receiver"]["pane_current_command"], json!("antigravity"));
    assert_eq!(team["team_owner"]["pane_id"], json!(CALLER));

    // `send leader` addresses that pane with buffered paste and a single Enter.
    let leader = leader_endpoint(&ws);
    assert_eq!((leader.pane_id.as_str(), leader.dialect.as_str()), (CALLER, "claude"));
    assert_eq!(leader.socket, socket(&ws));

    // Re-running the claim from the same pane is a renewal, not a takeover.
    let again = claim_leader(&hermetic, &ws, &panes, Some(CALLER), false);
    assert_eq!(json_output(&again)["ok"], json!(true));
    assert_eq!(team_state(&ws)["leader_receiver"]["pane_id"], json!(CALLER));
}

#[test]
fn native_provider_pane_is_never_downgraded_to_the_generic_dialect() {
    let hermetic = HermeticTestEnv::enter("generic-cli-native");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));

    let claim = claim_leader(&hermetic, &ws, &[(CALLER, "codex")], Some(CALLER), false);
    assert_eq!(json_output(&claim)["ok"], json!(true));
    assert_eq!(team_state(&ws)["leader_receiver"]["provider"], json!("codex"));
    assert_eq!(leader_endpoint(&ws).dialect, "codex");
}

#[test]
fn claim_outside_tmux_or_from_a_pane_that_is_not_live_is_still_refused() {
    let hermetic = HermeticTestEnv::enter("generic-cli-no-pane");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));
    let panes = [(CALLER, "antigravity")];

    let outside = claim_leader(&hermetic, &ws, &panes, None, true);
    assert_eq!(outside.status.code(), Some(1));
    assert_eq!(json_output(&outside)["reason"], json!("caller_pane_missing"));

    let gone = claim_leader(&hermetic, &ws, &panes, Some("%7"), true);
    assert_eq!(gone.status.code(), Some(1));
    assert_eq!(json_output(&gone)["reason"], json!("caller_pane_not_live"));

    assert!(team_state(&ws).get("team_owner").is_none());
    assert!(team_state(&ws).get("leader_receiver").is_none());
}

#[test]
fn worker_pane_cannot_take_the_leader_seat_even_with_confirm() {
    let hermetic = HermeticTestEnv::enter("generic-cli-worker");
    let ws = hermetic.workspace("claim");
    let mut team = live_leader_elsewhere(&ws);
    team["agents"] = json!({"worker": {"pane_id": CALLER, "status": "running",
        "provider": "claude", "native_endpoint": socket(&ws)}});
    seed_team(&ws, team);
    let before = team_state(&ws);

    // The worker's own CLI may be unattributed too: the fence is the pane, not the binary.
    for command in ["antigravity", "claude"] {
        let panes = [(CALLER, command), (OWNER, "codex")];
        let claim = claim_leader(&hermetic, &ws, &panes, Some(CALLER), true);
        assert_eq!(claim.status.code(), Some(1), "{command}");
        let value = json_output(&claim);
        assert_eq!(value["reason"], json!("caller_not_leader_shaped"), "{command}: {value}");
    }
    let after = team_state(&ws);
    assert_eq!(after["team_owner"], before["team_owner"]);
    assert_eq!(after["leader_receiver"], before["leader_receiver"]);
}

#[test]
fn live_leader_on_another_terminal_is_replaced_only_with_confirm() {
    let hermetic = HermeticTestEnv::enter("generic-cli-preempt");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, live_leader_elsewhere(&ws));
    let before = team_state(&ws);
    let panes = [(CALLER, "antigravity"), (OWNER, "codex")];

    let refused = claim_leader(&hermetic, &ws, &panes, Some(CALLER), false);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(json_output(&refused)["reason"], json!("force_confirm_required"));
    assert_eq!(team_state(&ws)["team_owner"], before["team_owner"]);
    assert_eq!(team_state(&ws)["leader_receiver"], before["leader_receiver"]);

    let taken = claim_leader(&hermetic, &ws, &panes, Some(CALLER), true);
    assert_eq!(json_output(&taken)["ok"], json!(true));
    let after = team_state(&ws);
    assert_eq!(after["leader_receiver"]["pane_id"], json!(CALLER));
    assert_eq!(after["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(after["team_owner"]["pane_id"], json!(CALLER));
    assert!(after["team_owner"]["owner_epoch"].as_u64() > before["team_owner"]["owner_epoch"].as_u64());
}

/// The caller's `$TMUX` names an absolute socket that the team state also records.
fn socket(ws: &Path) -> String {
    ws.join("leader.sock").to_string_lossy().into_owned()
}

fn live_leader_elsewhere(ws: &Path) -> Value {
    json!({
        "team_owner": {"pane_id": OWNER, "owner_epoch": 1, "provider": "codex",
            "leader_session_uuid": "owner"},
        "leader_receiver": {"status": "attached", "pane_id": OWNER, "owner_epoch": 1,
            "provider": "codex", "tmux_socket": socket(ws), "leader_session_uuid": "owner"}
    })
}

fn seed_team(ws: &Path, binding: Value) {
    let mut team = json!({
        "status": "alive",
        "tmux_socket": socket(ws),
        "session_name": "team-current",
        "team_dir": ws.to_string_lossy(),
        "agents": {}
    });
    for (key, value) in binding.as_object().unwrap() {
        team[key] = value.clone();
    }
    team_agent::state::persist::save_runtime_state(
        ws,
        &json!({
            "active_team_key": TEAM,
            "tmux_socket": socket(ws),
            "session_name": "team-current",
            "team_dir": ws.to_string_lossy(),
            "teams": {TEAM: team}
        }),
    )
    .unwrap();
}

fn team_state(ws: &Path) -> Value {
    team_agent::direct_delivery::snapshot(ws).unwrap()["teams"][TEAM].clone()
}

fn leader_endpoint(ws: &Path) -> team_agent::direct_delivery::Endpoint {
    team_agent::direct_delivery::directory(ws, Some(TEAM)).unwrap().endpoint("leader").unwrap()
}

/// Run `claim-leader` as the program in pane `caller` (`None`: outside tmux).
/// `panes` is every live pane on the caller's tmux server and what runs in it.
fn claim_leader(
    hermetic: &HermeticTestEnv,
    ws: &Path,
    panes: &[(&str, &str)],
    caller: Option<&str>,
    confirm: bool,
) -> Output {
    let fake_tmux = fake_tmux_dir(ws, panes, caller);
    let path = format!("{}:{}", fake_tmux.display(), std::env::var("PATH").unwrap_or_default());
    let tmux = format!("{},4242,0", socket(ws));
    let mut args = vec!["claim-leader", "--workspace", ws.to_str().unwrap(), "--team", TEAM, "--json"];
    if confirm {
        args.push("--confirm");
    }
    let mut env = vec![("PATH", path.as_str())];
    if let Some(pane) = caller {
        env.extend([("TMUX", tmux.as_str()), ("TMUX_PANE", pane)]);
    }
    hermetic.run_cli_env(ws, &args, &env)
}

/// A `tmux` that lists exactly `panes` and reports the caller's command.
/// It reports no pane PID, so attribution never reads a real process.
fn fake_tmux_dir(ws: &Path, panes: &[(&str, &str)], caller: Option<&str>) -> std::path::PathBuf {
    let bin_dir = ws.join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let lines = panes
        .iter()
        .map(|(pane, command)| {
            format!("{pane}\tteam-current\t0\tleader\t0\t/dev/ttys001\t{command}\t1\t{}\t1\t0", ws.display())
        })
        .collect::<Vec<_>>()
        .join("\n");
    let command = panes
        .iter()
        .find(|(pane, _)| Some(*pane) == caller)
        .map_or("", |(_, command)| command);
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in\n  *\" list-panes \"*)\n    printf '%s\\n' '{lines}'\n    exit 0\n    ;;\n  *\" display-message \"*)\n    printf '{command}\\n'\n    exit 0\n    ;;\n  *)\n    exit 0\n    ;;\nesac\n"
    );
    let tmux = bin_dir.join("tmux");
    std::fs::write(&tmux, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin_dir
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "claim-leader output must be JSON: {error}; stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}
