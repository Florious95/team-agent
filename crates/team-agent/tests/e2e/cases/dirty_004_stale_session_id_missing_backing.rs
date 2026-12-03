//! E2E-DIRTY-004 Stale session_id with missing backing refuses restart.

use crate::framework::*;
use serde_json::json;

#[test]
fn dirty_004_stale_session_id_missing_backing_refuses_restart() {
    let team_id = "dirty004";
    let ws = TestWorkspace::new(team_id).with_fake_spec(&["a"]);
    let qs = quick_start_fake(&ws, team_id);
    assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);

    park_team_panes_and_shutdown(
        &ws,
        team_id,
        &[
            "shutdown",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--keep-logs",
            "--json",
        ],
    );
    ws.seed_crashed_workers_for_restart(team_id, &["a"]);
    ws.mutate_agent_everywhere("a", |agent| {
        agent.insert("provider".to_string(), json!("copilot"));
        agent.insert("session_id".to_string(), json!("sess-dirty-004"));
        agent.insert("rollout_path".to_string(), json!("/missing/dirty004.jsonl"));
        agent.insert("first_send_at".to_string(), json!("2026-01-01T00:00:00Z"));
    });

    let out = run_ta(&ws, &["restart", ws.path().to_str().unwrap(), "--json"]);
    let j = out.json();
    assert_json_field_eq_bool(&j, "/ok", false);
    // Pin the refusal reason exactly: any refusal mentions "refused", and other resume
    // refusals mention "unresumable", so substring matches could not tell them apart.
    assert_eq!(
        j.get("status").and_then(|v| v.as_str()),
        Some("refused_session_backing_missing"),
        "restart must refuse with the missing-backing status; got {j}"
    );
    assert_eq!(j.get("unresumable_ids"), Some(&json!(["a"])), "only seat a is unresumable; got {j}");
    let unresumable = j.get("unresumable").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    assert_eq!(unresumable.len(), 1, "exactly one unresumable seat; got {j}");
    let seat = &unresumable[0];
    assert_eq!(seat.get("agent_id").and_then(|v| v.as_str()), Some("a"), "got {seat}");
    assert_eq!(
        seat.get("reason").and_then(|v| v.as_str()),
        Some("session_backing_store_missing"),
        "the refusal reason must be the missing session backing store; got {seat}"
    );
    assert_eq!(seat.get("session_id").and_then(|v| v.as_str()), Some("sess-dirty-004"), "got {seat}");
    assert!(
        seat.get("checked_paths")
            .and_then(|v| v.as_array())
            .is_some_and(|paths| paths.iter().any(|path| path == "/missing/dirty004.jsonl")),
        "the refusal must list the missing rollout path it checked; got {seat}"
    );
}
