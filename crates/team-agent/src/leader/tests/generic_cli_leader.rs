//! Any external agent CLI running in a live tmux pane can lead a team: no native
//! adapter, no `TEAM_AGENT_LEADER_PROVIDER`. Refusals stay keyed on the pane
//! (outside tmux, not live, a worker's pane, a live leader elsewhere), never on
//! the name of the binary running in it.

use super::*;
use crate::leader::provider_attribution::GENERIC_LEADER_PROVIDER;
use crate::transport::test_support::OfflineTransport;
use crate::transport::{PaneInfo, SessionName};
use serde_json::json;
use std::time::{Duration, Instant};

const ENDPOINT: &str = "/tmp/ta-generic-cli-leader.sock";
const TEAM: &str = "alpha";

fn workspace(tag: &str, team_state: Value) -> PathBuf {
    let ws = p2_temp_ws(&format!("generic_cli_{tag}"));
    let _ = std::fs::remove_dir_all(ws.join(".team"));
    crate::state::persist::save_runtime_state(&ws, &json!({"teams": {TEAM: team_state}})).unwrap();
    ws
}

// No PID: attribution must not read a real process of this machine.
fn pane(id: &str, command: &str, cwd: &Path) -> PaneInfo {
    PaneInfo {
        pane_id: PaneId::new(id),
        session: SessionName::new("1"),
        window_index: Some(0),
        window_name: None,
        pane_index: Some(0),
        tty: None,
        current_command: Some(command.to_string()),
        current_path: Some(cwd.to_path_buf()),
        active: true,
        pane_pid: None,
        leader_env: Default::default(),
    }
}

fn in_tmux<T>(caller: Option<&str>, panes: Vec<PaneInfo>, f: impl FnOnce() -> T) -> T {
    let tmux = format!("{ENDPOINT},1,0");
    let _env = EnvGuard::apply(&[
        ("TMUX", caller.map(|_| tmux.as_str())),
        ("TMUX_PANE", caller),
        ("TEAM_AGENT_LEADER_PROVIDER", None),
        ("TEAM_AGENT_LEADER_PANE_ID", None),
        ("TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE", None),
        ("TEAM_AGENT_ID", None),
    ]);
    let transport = OfflineTransport::default().with_tmux_endpoint(ENDPOINT).with_targets(panes);
    crate::transport_factory::with_leader_endpoint_transport(ENDPOINT, transport, f)
}

fn team_state(ws: &Path) -> Value {
    crate::state::persist::load_runtime_state(ws).unwrap()["teams"][TEAM].clone()
}

fn live_leader_elsewhere() -> Value {
    json!({
        "agents": {},
        "team_owner": {"pane_id": "%5", "owner_epoch": 1, "provider": "codex",
            "leader_session_uuid": "c1e3f7a7aeaed95491667b4d9c3ce6fb"},
        "leader_receiver": {"status": "attached", "pane_id": "%5", "owner_epoch": 1,
            "provider": "codex", "tmux_socket": ENDPOINT, "discovery": "env_pane",
            "leader_session_uuid": "c1e3f7a7aeaed95491667b4d9c3ce6fb"}
    })
}

#[test]
#[serial_test::serial(env)]
fn external_cli_pane_claims_a_vacant_team_and_receives_leader_delivery() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let ws = workspace("vacant", json!({"agents": {}}));
    let panes = vec![pane("%0", "antigravity", &ws)];
    in_tmux(Some("%0"), panes, || {
        let claim = claim_leader(&ws, Some(TEAM), false).unwrap();
        assert!(claim.ok, "{claim:?}");
        assert_eq!(claim.status, LeaseStatus::Claimed);
        assert_eq!(claim.receiver.as_ref().map(|receiver| receiver.provider), Some(GENERIC_LEADER_PROVIDER));

        // The label selects a dialect; the observed command stays honest.
        let state = team_state(&ws);
        assert_eq!(state["leader_receiver"]["pane_id"], json!("%0"));
        assert_eq!(state["leader_receiver"]["status"], json!("attached"));
        assert_eq!(state["leader_receiver"]["provider"], json!("claude"));
        assert_eq!(state["leader_receiver"]["pane_current_command"], json!("antigravity"));
        assert_eq!(state["team_owner"]["pane_id"], json!("%0"));

        // `send leader` addressing and doctor's L6 return probe: the generic
        // leader is reachable and gets buffered paste plus a single Enter.
        let directory = crate::direct_delivery::directory(&ws, Some(TEAM)).unwrap();
        let endpoint = directory.probe("leader", Instant::now() + Duration::from_secs(2)).unwrap();
        assert_eq!((endpoint.pane_id.as_str(), endpoint.dialect.as_str()), ("%0", "claude"));
        assert_eq!(endpoint.socket, ENDPOINT);

        // Re-running the claim from the same pane is a renewal, not a takeover.
        let again = claim_leader(&ws, Some(TEAM), false).unwrap();
        assert!(again.ok, "{again:?}");
        assert_eq!(team_state(&ws)["leader_receiver"]["pane_id"], json!("%0"));
    });
}

#[test]
#[serial_test::serial(env)]
fn native_provider_pane_is_never_downgraded_to_the_generic_dialect() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let ws = workspace("native", json!({"agents": {}}));
    in_tmux(Some("%0"), vec![pane("%0", "codex", &ws)], || {
        let claim = claim_leader(&ws, Some(TEAM), false).unwrap();
        assert!(claim.ok, "{claim:?}");
        assert_eq!(team_state(&ws)["leader_receiver"]["provider"], json!("codex"));
    });
}

#[test]
#[serial_test::serial(env)]
fn claim_outside_tmux_or_from_a_dead_pane_is_still_refused() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let ws = workspace("no_pane", json!({"agents": {}}));
    let outside = in_tmux(None, vec![pane("%0", "antigravity", &ws)], || {
        claim_leader(&ws, Some(TEAM), true).unwrap()
    });
    assert!(!outside.ok);
    assert_eq!(outside.reason, Some(LeaseReason::NotInTmuxPane));

    let dead = in_tmux(Some("%9"), vec![pane("%0", "antigravity", &ws)], || {
        claim_leader(&ws, Some(TEAM), true).unwrap()
    });
    assert!(!dead.ok);
    assert_eq!(dead.reason, Some(LeaseReason::CallerPaneNotLive));
    assert!(team_state(&ws).get("team_owner").is_none());
}

#[test]
#[serial_test::serial(env)]
fn worker_pane_cannot_take_the_leader_seat_even_with_confirm() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut state = live_leader_elsewhere();
    state["agents"] = json!({"worker": {"pane_id": "%0", "status": "running",
        "provider": "claude", "native_endpoint": ENDPOINT}});
    let ws = workspace("worker", state);
    let before = team_state(&ws);
    // The worker's own CLI is unattributed too: the fence is the pane, not the binary.
    for command in ["antigravity", "claude"] {
        let panes = vec![pane("%0", command, &ws), pane("%5", "codex", &ws)];
        let claim = in_tmux(Some("%0"), panes, || claim_leader(&ws, Some(TEAM), true).unwrap());
        assert!(!claim.ok, "{command}: {claim:?}");
        assert_eq!(claim.reason, Some(LeaseReason::CallerNotLeaderShaped), "{command}");
    }
    let after = team_state(&ws);
    assert_eq!(after["team_owner"], before["team_owner"]);
    assert_eq!(after["leader_receiver"], before["leader_receiver"]);
}

#[test]
#[serial_test::serial(env)]
fn live_leader_on_another_terminal_is_preempted_only_with_confirm() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let ws = workspace("preempt", live_leader_elsewhere());
    let before = team_state(&ws);
    let panes = || vec![pane("%0", "antigravity", &ws), pane("%5", "codex", &ws)];

    let refused = in_tmux(Some("%0"), panes(), || claim_leader(&ws, Some(TEAM), false).unwrap());
    assert!(!refused.ok, "{refused:?}");
    assert!(matches!(
        refused.reason,
        Some(LeaseReason::PreviousOwnerAliveRefused | LeaseReason::ForceConfirmRequired)
    ), "{refused:?}");
    assert_eq!(team_state(&ws)["team_owner"], before["team_owner"]);
    assert_eq!(team_state(&ws)["leader_receiver"], before["leader_receiver"]);

    let taken = in_tmux(Some("%0"), panes(), || claim_leader(&ws, Some(TEAM), true).unwrap());
    assert!(taken.ok, "{taken:?}");
    let after = team_state(&ws);
    assert_eq!(after["leader_receiver"]["pane_id"], json!("%0"));
    assert_eq!(after["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(after["team_owner"]["pane_id"], json!("%0"));
    assert!(after["team_owner"]["owner_epoch"].as_u64() > before["team_owner"]["owner_epoch"].as_u64());
}
