#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;

fn registered() -> RegisteredNode {
    RegisteredNode {
        name: "worker".to_string(),
        provider: "pi".to_string(),
        model: None,
        effort: None,
        endpoint: Some("/tmp/tmux socket/o'k".to_string()),
        session: Some("sess".to_string()),
        window: Some("win".to_string()),
        pane: Some("%7".to_string()),
        lifecycle: None,
    }
}

fn probe(method: &str) -> ProbeNode {
    ProbeNode {
        socket: "/tmp/tmux socket/o'k".to_string(),
        session: "sess".to_string(),
        window: "win".to_string(),
        pane: "%7".to_string(),
        provider: "pi".to_string(),
        activity: "idle".to_string(),
        health: "normal".to_string(),
        session_name: Some("pi-session".to_string()),
        evidence_method: Some(method.to_string()),
    }
}

fn producer_error_envelope() -> &'static [u8] {
    br#"{"schema_version":1,"socket":"/tmp/sock","sampled_at":"2026-01-01T00:00:00Z","nodes":[],"error":{"kind":"tmux_inventory","message":"missing"}}"#
}

#[test]
fn status_model_effort_project_accepted_launch_settings_in_all_runtime_states() {
    for settings in [(None, None), (Some("openai-codex/gpt-6-luna"), Some("max"))] {
        let mut node = registered();
        node.model = settings.0.map(str::to_string);
        node.effort = settings.1.map(str::to_string);
        for lifecycle in [None, Some("stopped")] {
            node.lifecycle = lifecycle.map(str::to_string);
            for sample in [
                None,
                Some(ProbeResult {
                    nodes: vec![probe("pi_activity_channel")],
                    ..Default::default()
                }),
            ] {
                let value = project_node(&node, Some(&sample)).into_json();
                assert_eq!(value["model"], json!(settings.0));
                assert_eq!(value["effort"], json!(settings.1));
                let human = format_brief_node(&value).unwrap();
                assert!(human.contains(&format!(
                    "model: {} effort: {}",
                    settings.0.unwrap_or("null"),
                    settings.1.unwrap_or("null")
                )));
                let diagnostics = usize::from(value.get("observation_reason").is_some());
                assert_eq!(value.as_object().unwrap().len(), 9 + diagnostics);
                if value["runtime_status"] == "unknown" {
                    assert!(!value["observation_reason"].as_str().unwrap().is_empty());
                }
            }
        }
    }
}

#[test]
fn status_model_effort_use_canonical_runtime_roster_not_stale_projection() {
    let state = json!({
        "active_team_key": "selected",
        "agents": {"worker": {"model": "stale-model", "effort": "low"}},
        "teams": {"selected": {"agents": {
            "worker": {"model": "accepted-model", "effort": "max"},
            "plain": {}
        }}}
    });
    let selected = registered_nodes(&state, Some("worker"));
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].model.as_deref(), Some("accepted-model"));
    assert_eq!(selected[0].effort.as_deref(), Some("max"));
    let plain = registered_nodes(&state, Some("plain"));
    assert!(plain[0].model.is_none());
    assert!(plain[0].effort.is_none());
}

#[test]
fn pi_pane_title_is_unknown_not_idle() {
    let node = registered();
    let observed = probe("pane_title");
    let projected = project_node(
        &node,
        Some(&Some(ProbeResult {
            nodes: vec![observed],
            ..Default::default()
        })),
    );
    assert_eq!(projected.runtime_status, "running");
    assert_eq!(projected.activity, "unknown");
    assert_eq!(projected.health, "unknown");
}

#[test]
fn exact_probe_generates_quoted_window_pane_command() {
    let node = registered();
    let observed = probe("pi_activity_channel");
    let projected = project_node(
        &node,
        Some(&Some(ProbeResult {
            nodes: vec![observed],
            ..Default::default()
        })),
    );
    assert_eq!(projected.activity, "idle");
    assert_eq!(
        projected.tmux_command.as_deref(),
        Some("tmux -S '/tmp/tmux socket/o'\\''k' attach -t 'sess:win.%7'"),
    );
}

#[test]
fn stopped_registration_is_retained_without_sample() {
    let mut node = registered();
    node.lifecycle = Some("stopped".to_string());
    let projected = project_node(&node, None);
    assert_eq!(projected.runtime_status, "stopped");
    assert_eq!(projected.activity, "unknown");
    assert!(projected.tmux_command.is_none());
}

#[test]
fn stopped_with_live_sample_is_unknown_conflict() {
    let mut node = registered();
    node.lifecycle = Some("stopped".to_string());
    let observed = probe("pi_activity_channel");
    let projected = project_node(
        &node,
        Some(&Some(ProbeResult {
            nodes: vec![observed],
            ..Default::default()
        })),
    );
    assert_eq!(projected.runtime_status, "unknown");
    assert!(projected.tmux_command.is_none());
}

#[test]
fn stopped_with_duplicate_live_samples_is_unknown_conflict() {
    let mut node = registered();
    node.lifecycle = Some("stopped".to_string());
    let projected = project_node(
        &node,
        Some(&Some(ProbeResult {
            nodes: vec![probe("pi_activity_channel"), probe("pi_activity_channel")],
            ..Default::default()
        })),
    );
    assert_eq!(projected.runtime_status, "unknown");
    assert!(projected.tmux_command.is_none());
}

#[test]
fn zero_matches_is_unknown_not_panic() {
    let node = registered();
    let mut observed = probe("pi_activity_channel");
    observed.pane = "%9".to_string();
    let projected = project_node(
        &node,
        Some(&Some(ProbeResult {
            nodes: vec![observed],
            ..Default::default()
        })),
    );
    assert_eq!(projected.runtime_status, "unknown");
}

#[test]
fn multiple_matches_is_unknown_not_indexed() {
    let node = registered();
    let projected = project_node(
        &node,
        Some(&Some(ProbeResult {
            nodes: vec![probe("pi_activity_channel"), probe("pi_activity_channel")],
            ..Default::default()
        })),
    );
    assert_eq!(projected.runtime_status, "unknown");
}

// Frozen 1257e8e3 used `br"{\"error\":\"missing\"}"`, which is not a valid
// raw byte string (VERIFY compile gate: unknown start of token `\\`).
// Keep that failure as history; this regression uses a real producer envelope.
#[test]
fn parse_probe_rejects_producer_error_envelope() {
    assert!(parse_probe(producer_error_envelope(), "/tmp/sock").is_err());
}

#[test]
fn parse_probe_rejects_exit_zero_error_with_nodes() {
    let bytes = br#"{"schema_version":1,"socket":"/tmp/sock","sampled_at":"2026-01-01T00:00:00Z","nodes":[{"socket":"/tmp/sock","session":"sess","window_name":"win","pane_id":"%7","provider":"pi","activity":"idle","health":"normal","evidence":{"method":"pi_activity_channel"}}],"error":{"kind":"corpus_error","message":"providers corpus failed"}}"#;
    assert!(parse_probe(bytes, "/tmp/sock").is_err());
}

#[test]
fn parse_probe_rejects_wrong_report_socket() {
    let bytes = br#"{"schema_version":1,"socket":"/tmp/other","sampled_at":"2026-01-01T00:00:00Z","nodes":[]}"#;
    assert!(parse_probe(bytes, "/tmp/sock").is_err());
}

#[test]
fn parse_probe_accepts_matching_producer_report() {
    let bytes = br#"{"schema_version":1,"socket":"/tmp/sock","sampled_at":"2026-01-01T00:00:00Z","nodes":[{"socket":"/tmp/sock","session":"sess","window_name":"win","pane_id":"%7","provider":"pi","activity":"idle","health":"normal","session_name":"pi-session","evidence":{"method":"pi_activity_channel"}}]}"#;
    let parsed = parse_probe(bytes, "/tmp/sock").expect("valid producer report");
    assert_eq!(parsed.nodes.len(), 1);
    assert_eq!(parsed.nodes[0].pane, "%7");
}
