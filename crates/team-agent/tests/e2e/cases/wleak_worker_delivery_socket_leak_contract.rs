//! E2E-WLEAK 0.5.11 RED contracts: worker delivery must validate cached pane
//! ownership before injection.
//!
//! References:
//! - `.team/artifacts/worker-delivery-socket-leak-locate.md` §8 contracts 1-6.
//! - CR red-line spirit: pane id is physical metadata, not worker identity.
//!
//! User-visible contract: sending to worker `a`, or to a named leader binding,
//! can never land in another worker's pane just because a state pane id is stale.
//!
//! ---
//! purpose: Prove worker delivery target ownership and preserve physical timeout evidence
//! contract:
//!   provides:
//!     - name: wleak delivery cases
//!       what: Distinguishes stale, foreign, and physically valid tmux targets
//!   depends:
//!     - crate::framework::TestWorkspace
//!     - messaging delivery events and team.db
//!     - per-team tmux socket
//! boundary:
//!   - Test-only safety and metadata contracts; no production delivery edits
//!
//! maturity: wired
//! ---

use crate::framework::*;
use crate::support::source_walker::source_tree;
use crate::support::topology_issue_ids::WORKER_PANE_BINDING_STALE;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;

#[test]
fn wleak_published_endpoint_wins_over_advisory_window_names() {
    let fixture = direct_fixture::DirectFixture::new();
    let foreign = direct_fixture::DirectFixture::new();
    let mut state = direct_state(&fixture);
    state["teams"]["current"]["agents"]["worker-1"]["window"] = json!("foreign-window");
    state["teams"]["current"]["session_name"] = json!("stale-session-name");
    fixture.set_state(&state);
    let value = direct_cli(&fixture, &["worker-1", "endpoint-authority"]);
    assert_eq!(value["delivery"], "physical");
    fixture.received("Team Agent message from operator:\n\nendpoint-authority");
    assert!(std::fs::read(foreign.root.join("received")).unwrap().is_empty());
    assert!(!fixture.root.join(".team/runtime/team.db").exists());
}

#[test]
fn wleak_unreachable_selected_socket_never_falls_back_to_another_socket() {
    let fixture = direct_fixture::DirectFixture::new();
    let foreign = direct_fixture::DirectFixture::new();
    let mut state = direct_state(&fixture);
    state["teams"]["current"]["tmux_socket"] = json!(fixture.root.join("absent.sock"));
    state["teams"]["current"]["agents"]["worker-1"]["pane_id"] = json!(foreign.pane);
    fixture.set_state(&state);
    let value = direct_cli(&fixture, &["worker-1", "must-not-cross-sockets"]);
    // R-M1b (M1 store-first): the unreachable selected socket yields a stored, undelivered record.
    assert_direct_stored_not_delivered(&fixture, &value);
    assert!(std::fs::read(fixture.root.join("received")).unwrap().is_empty());
    assert!(std::fs::read(foreign.root.join("received")).unwrap().is_empty());
    assert!(!fixture.root.join(".team/runtime/team.db").exists());
}

#[test]
fn wleak_failed_send_does_not_replay_after_endpoint_repair() {
    let fixture = direct_fixture::DirectFixture::new();
    let original = direct_state(&fixture);
    let mut state = original.clone();
    state["teams"]["current"]["agents"]["worker-1"]["pane_id"] = json!("%999999");
    fixture.set_state(&state);
    let failed = direct_cli(&fixture, &["worker-1", "manual-retry"]);
    // R-M1b (M1 store-first): stored, not delivered; repair must not replay it (counted below).
    assert_direct_stored_not_delivered(&fixture, &failed);
    fixture.set_state(&original);
    let sent = direct_cli(&fixture, &["worker-1", "manual-retry"]);
    assert_eq!(sent["delivery"], "physical");
    fixture.received("Team Agent message from operator:\n\nmanual-retry");
    assert_eq!(std::fs::read_to_string(fixture.root.join("received")).unwrap().matches("manual-retry").count(), 1);
    assert!(!fixture.root.join(".team/runtime/team.db").exists());
}

#[test]
fn wleak_send_receipt_records_physical_target_without_coordinator_events() {
    let fixture = direct_fixture::DirectFixture::new();
    let value = direct_cli(&fixture, &["worker-1", "physical-receipt"]);
    assert_eq!(value["status"], "sent");
    assert_eq!(value["pane_id"], fixture.pane);
    assert_eq!(value["recipient"], "worker-1");
    assert_eq!(value["delivery"], "physical");
    assert_eq!(value["accepted"], Value::Null);
    // R-M1a (M1 store-first): the physical receipt names its durable inbox record.
    assert!(fixture.inbox("worker-1").iter().any(|record| record["message_id"] == value["message_id"]), "{value}");
    fixture.received("Team Agent message from operator:\n\nphysical-receipt");
    assert!(!fixture.root.join(".team/logs/events.jsonl").exists());
}

#[test]
fn wleak_nonlive_published_pane_never_reports_physical_success() {
    let fixture = direct_fixture::DirectFixture::new();
    let mut state = direct_state(&fixture);
    state["teams"]["current"]["agents"]["worker-1"]["pane_id"] = json!("%999999");
    fixture.set_state(&state);
    let value = direct_cli(&fixture, &["worker-1", "nonlive-pane"]);
    // R-M1b (M1 store-first): a non-live pane never reports physical success; the record is stored.
    assert_direct_stored_not_delivered(&fixture, &value);
    assert!(std::fs::read(fixture.root.join("received")).unwrap().is_empty());
}

#[test]
fn wleak_stale_session_and_window_do_not_veto_an_explicit_live_pane() {
    let fixture = direct_fixture::DirectFixture::new();
    let mut state = direct_state(&fixture);
    state["teams"]["current"]["session_name"] = json!("missing-session");
    state["teams"]["current"]["agents"]["worker-1"]["window"] = json!("missing-window");
    fixture.set_state(&state);
    let value = direct_cli(&fixture, &["worker-1", "no-session-gate"]);
    assert_eq!(value["delivery"], "physical");
    fixture.received("Team Agent message from operator:\n\nno-session-gate");
}

#[test]
fn wleak_named_leader_uses_published_socket_without_cross_socket_fallback() {
    let fixture = direct_fixture::DirectFixture::new();
    let foreign = direct_fixture::DirectFixture::new();
    let value = direct_cli(&fixture, &["--to-name", "current/leader", "named-leader"]);
    assert_eq!(value["delivery"], "physical");
    assert_eq!(value["recipient"], "leader");
    // c28a675f: the fixture leader is a distinct pane (no leader/worker collision).
    fixture.leader_received("Team Agent message from operator:\n\nnamed-leader");
    assert!(std::fs::read(foreign.root.join("received")).unwrap().is_empty());
    assert!(std::fs::read(foreign.root.join("leader-received")).unwrap().is_empty());
}

#[test]
fn wleak_start_agent_rejects_stale_cached_foreign_pane() {
    let team_id = "wleak004";
    let ws = TestWorkspace::new(team_id).with_fake_spec(&["a", "b"]);
    let ws_path = ws.path().to_str().unwrap();
    let qs = quick_start_fake(&ws, team_id);
    assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);
    let _guard = TmuxServerGuard::for_workspace(&ws);

    let session = worker_session_name(&ws, team_id);
    let pane_b = pane_for_window(&ws, &session, "b");
    // Start only admits stopped seats; poison the tuple after stopping its owner.
    let stop = run_ta(&ws, &["stop-agent", "a", "--workspace", ws_path, "--json"]);
    assert!(
        stop.is_success(),
        "stop-agent must succeed before corrupting the cached tuple; stdout={} stderr={}",
        stop.stdout,
        stop.stderr
    );
    write_agent_pane_tuple(&ws, "a", &pane_b);
    let state_before = std::fs::read(ws.state_json_path()).expect("read state.json before start");
    let pane_b_before = pane_for_window(&ws, &session, "b");

    let start = run_ta(
        &ws,
        &[
            "start-agent",
            "a",
            "--workspace",
            ws_path,
            "--no-display",
            "--json",
        ],
    );
    // c8639440 (same two arms as stage3 :723 and role_lifecycle case 7): the
    // poisoned tuple yields either a fresh pane for a, or the typed pre-spawn
    // "ownership/liveness is unverified" refusal that changes nothing.
    if start.is_success() {
        let state = ws.read_state();
        let agent = state_agent(&state, "a");
        assert_ne!(
            agent.get("pane_id").and_then(Value::as_str),
            Some(pane_b.pane_id.as_str()),
            "start-agent must not rebind a stale worker to the live peer pane; agent={agent}"
        );
        assert_eq!(
            agent.get("window").and_then(Value::as_str),
            Some("a"),
            "start-agent must preserve the intended worker window after rejecting the stale pane; agent={agent}"
        );
    } else {
        let refusal = start.json();
        assert!(
            refusal["ok"] == false
                && refusal["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("ownership/liveness is unverified")),
            "a refused start-agent must be the typed unverified refusal; stdout={} stderr={}",
            start.stdout,
            start.stderr
        );
        assert!(
            std::fs::read(ws.state_json_path()).expect("read state.json after start") == state_before,
            "a refused start-agent must leave state.json bytes unchanged; refusal={refusal}"
        );
        assert!(
            !tmux_window_exists_for_workspace(&ws, &session, "a"),
            "a refused start-agent must not spawn a pane in window a; refusal={refusal}"
        );
    }
    let pane_b_after = pane_for_window(&ws, &session, "b");
    assert_eq!(
        (pane_b_after.pane_id.as_str(), pane_b_after.pane_pid),
        (pane_b_before.pane_id.as_str(), pane_b_before.pane_pid),
        "start-agent must leave b's pane id and PID untouched; stdout={}",
        start.stdout
    );
    let pane_b_dead = Command::new("tmux")
        .args(["-S", &state_socket(&ws), "display-message", "-p", "-t", &pane_b_after.pane_id, "#{pane_dead}"])
        .output()
        .expect("probe b's pane liveness");
    assert_eq!(
        String::from_utf8_lossy(&pane_b_dead.stdout).trim(),
        "0",
        "b's pane must stay live; status={} stderr={}",
        pane_b_dead.status,
        String::from_utf8_lossy(&pane_b_dead.stderr)
    );
}

#[test]
fn wleak_diagnose_exposes_stale_worker_pane_binding() {
    let team_id = "wleak005";
    let ws = TestWorkspace::new(team_id).with_fake_spec(&["a", "b"]);
    let ws_path = ws.path().to_str().unwrap();
    let qs = quick_start_fake(&ws, team_id);
    assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);
    let _guard = TmuxServerGuard::for_workspace(&ws);

    let session = worker_session_name(&ws, team_id);
    let pane_b = pane_for_window(&ws, &session, "b");
    write_agent_pane_tuple(&ws, "a", &pane_b);

    let out = run_ta(&ws, &["doctor", "--workspace", ws_path, "--json"]);
    let body = out.json();
    assert_eq!(
        body.pointer("/ok").and_then(Value::as_bool),
        Some(false),
        "WLEAK RED: diagnose must fail dirty when worker cached pane belongs to another window; json={body}"
    );
    // 262f6cdb: doctor v1 reports the stale binding as a failed seats link (L3)
    // naming seat a, instead of a typed issues[0] record.
    let seats = doctor_link(&body, "L3");
    assert!(
        seats["status"] == "FAIL" && seats["message"].as_str().unwrap_or_default().contains("a:"),
        "WLEAK RED: diagnose must fail the seats link for a's stale worker pane binding; json={body}"
    );
}

#[test]
fn wleak_source_guard_does_not_cross_socket_enumerate_for_worker_delivery() {
    let messaging = source_tree(&["src/messaging"]);
    let forbidden = [
        "tmux_socket_roots",
        "probes_real_tmux_socket_roots",
        "list-sessions",
        "tmux_socket_name_transport",
        "for_tmux_endpoint",
    ]
    .into_iter()
    .filter(|needle| messaging.contains(needle))
    .collect::<Vec<_>>();
    assert!(
        forbidden.is_empty(),
        "W6 guard: worker delivery path must not enumerate/search across tmux sockets to recover a pane; forbidden markers={forbidden:?}"
    );
}

#[test]
fn wleak_source_guard_keeps_send_status_semantics_honest() {
    let delivery_surface = source_tree(&["src/messaging", "src/cli/send.rs"]);
    let stale_to_queued = format!("{WORKER_PANE_BINDING_STALE}\") => \"queued\"");
    assert!(
        !delivery_surface.contains(&stale_to_queued),
        "W7 guard: stale worker pane binding must not be weakened to queued/accepted success copy"
    );
}

#[path = "../../support/direct_fixture.rs"]
mod direct_fixture;

/// R-M1b (M1 store-first): exit 0 / ok:true, stored with an explained delivery_error, nothing typed,
/// no physical delivery claimed, and the record is in worker-1's durable inbox.
fn assert_direct_stored_not_delivered(fixture: &direct_fixture::DirectFixture, value: &Value) {
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["status"], "stored", "{value}");
    assert_eq!(value["live"], false, "{value}");
    assert_eq!(value["submission"], "not_attempted", "{value}");
    assert!(value["delivery_error"].as_str().is_some_and(|error| !error.is_empty()), "{value}");
    assert!(value.get("delivery").is_none(), "{value}");
    assert!(fixture.inbox("worker-1").iter().any(|record| record["message_id"] == value["message_id"]), "{value}");
}

fn direct_state(fixture: &direct_fixture::DirectFixture) -> Value {
    serde_json::from_slice(&std::fs::read(fixture.root.join(".team/runtime/state.json")).unwrap()).unwrap()
}

/// An unbound CLI caller: since a68f07e4 its messages read `from operator`.
fn direct_cli(fixture: &direct_fixture::DirectFixture, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args(["send", "--detail"]).args(args).args(["--workspace", fixture.root.to_str().unwrap(), "--json"])
        .env_remove("TMUX").env_remove("TMUX_PANE")
        .env_remove("TEAM_AGENT_ID").env_remove("TEAM_AGENT_AGENT_ID")
        .env_remove("TEAM_AGENT_WORKSPACE").env_remove("TEAM_AGENT_OWNER_TEAM_ID")
        .env_remove("TEAM_AGENT_TEAM_ID").output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.success(), value["ok"] == true, "{} {}", value, String::from_utf8_lossy(&output.stderr));
    value
}

#[derive(Debug, Clone)]
struct PaneSnapshot {
    pane_id: String,
    pane_pid: i64,
}

struct TmuxServerGuard {
    socket: String,
}

impl TmuxServerGuard {
    fn for_workspace(ws: &TestWorkspace) -> Self {
        let socket = state_socket(ws);
        assert!(
            socket.contains("/ta-"),
            "test must only guard a private team-agent tmux socket, got {socket:?}"
        );
        ws.register_owned_tmux_socket(PathBuf::from(&socket).as_path());
        Self { socket }
    }
}

impl Drop for TmuxServerGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
            .output();
    }
}

fn write_agent_pane_tuple(ws: &TestWorkspace, agent_id: &str, pane: &PaneSnapshot) {
    ws.mutate_agent_everywhere(agent_id, |agent| {
        agent.insert("pane_id".to_string(), json!(pane.pane_id));
        agent.insert("pane_pid".to_string(), json!(pane.pane_pid));
    });
}

fn pane_for_window(ws: &TestWorkspace, session: &str, window: &str) -> PaneSnapshot {
    let socket = state_socket(ws);
    let out = Command::new("tmux")
        .args([
            "-S",
            &socket,
            "list-panes",
            "-t",
            &format!("{session}:{window}"),
            "-F",
            "#{pane_id}|#{pane_pid}",
        ])
        .output()
        .unwrap_or_else(|e| panic!("tmux list-panes {session}:{window}: {e}"));
    assert!(
        out.status.success(),
        "tmux list-panes failed for {session}:{window}; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = String::from_utf8_lossy(&out.stdout);
    let line = raw
        .lines()
        .next()
        .unwrap_or_else(|| panic!("no pane for {session}:{window}; output={raw:?}"));
    let (pane_id, pane_pid) = line
        .split_once('|')
        .unwrap_or_else(|| panic!("bad pane line {line:?}"));
    PaneSnapshot {
        pane_id: pane_id.to_string(),
        pane_pid: pane_pid
            .parse()
            .unwrap_or_else(|e| panic!("parse pane_pid {pane_pid:?}: {e}")),
    }
}

fn state_socket(ws: &TestWorkspace) -> String {
    ws.read_state()
        .get("tmux_socket")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}
