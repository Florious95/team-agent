use super::*;

pub(super) fn compact_status(full: Value) -> Value {
    let not_ready = compact_not_ready(&full);
    let ready = compact_ready(&full, &not_ready);
    let grok_slot = full.get("grok_slot").cloned().unwrap_or(Value::Null);
    let grok_identity_slot_ok = grok_slot.get("consistent").and_then(Value::as_bool) == Some(true)
        && grok_slot.get("readable").and_then(Value::as_bool) == Some(true);
    json!({
        "ok": true,
        "team": full.get("team").cloned().unwrap_or(Value::Null),
        "session_name": full.get("session_name").cloned().unwrap_or(Value::Null),
        "leader_attach_command": full.get("leader_attach_command").cloned().unwrap_or(Value::Null),
        "ready": ready,
        "not_ready": not_ready,
        "grok_slot": grok_slot,
        "grok_identity_slot_ok": grok_identity_slot_ok,
        "agents": compact_agents(full.get("agents")),
    })
}

/// Synthesized readiness boolean for the slim payload. Stricter than the
/// raw `readiness.ready` because it also folds in coordinator + schema +
/// tmux session presence so operators don't need to read separate booleans.
pub(super) fn compact_ready(full: &Value, not_ready: &Value) -> bool {
    not_ready.is_null()
        && full
            .get("readiness")
            .and_then(|r| r.get("ready"))
            .and_then(Value::as_bool)
            .unwrap_or(false)

}

/// Returns `Value::Null` when fully ready, otherwise an object:
/// `{"reasons": [...], "agents": [...]}` listing every gating issue.
pub(super) fn compact_not_ready(full: &Value) -> Value {
    let reasons = not_ready_reasons(full);
    if reasons.is_empty() {
        return Value::Null;
    }
    let agents = full
        .get("incomplete_session_capture_agents")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| {
            full.get("pending_session_agent_ids")
                .and_then(Value::as_array)
                .cloned()
        })
        .unwrap_or_default();
    let mut obj = Map::new();
    obj.insert(
        "reasons".to_string(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    obj.insert("agents".to_string(), Value::Array(agents));
    if let Some(next_action) = full
        .pointer("/readiness/next_action")
        .and_then(Value::as_str)
    {
        let truly_unbound = full.pointer("/readiness/state").and_then(Value::as_str)
            == Some("leader_receiver_unbound");
        if !next_action.contains("claim-leader") || truly_unbound {
            obj.insert(
                "next_action".to_string(),
                Value::String(next_action.to_string()),
            );
        }
    }
    Value::Object(obj)
}

pub(super) fn not_ready_reasons(full: &Value) -> Vec<String> {
    let mut reasons = Vec::new();
    if full.get("tmux_session_present").and_then(Value::as_bool) == Some(false) {
        reasons.push("tmux_session_missing".to_string());
    }
    if let Some(issues) = full.pointer("/runtime/issues").and_then(Value::as_array) {
        reasons.extend(issues.iter().filter_map(|issue| issue["id"].as_str()).map(str::to_owned));
    }
    if full["agents"].as_object().is_some_and(|agents| agents.values().any(|row| row["stale_reason"] == "worker_provider_exited")) {
        reasons.push("worker_provider_exited".into());
    }
    if full["agents"].as_object().is_some_and(|agents| {
        agents
            .values()
            .any(|row| row["stale_reason"] == "pi_rpc_unverified")
    }) {
        reasons.push("pi_rpc_unverified".into());
    }
    let readiness = full.get("readiness");
    if readiness
        .and_then(|r| r.get("all_spawned"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        reasons.push("workers_not_spawned".to_string());
    }
    if readiness
        .and_then(|r| r.get("all_attached_receiver"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        reasons.push("leader_receiver_unbound".to_string());
    }
    if readiness
        .and_then(|r| r.get("session_capture_complete"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        reasons.push("session_capture_incomplete".to_string());
    }
    if readiness
        .and_then(|r| r.get("awaiting_trust_prompt"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        reasons.push("awaiting_trust_prompt".to_string());
    }
    let grok_slot = full.get("grok_slot");
    let grok_readable = grok_slot
        .and_then(|slot| slot.get("readable"))
        .and_then(Value::as_bool);
    let grok_consistent = grok_slot
        .and_then(|slot| slot.get("consistent"))
        .and_then(Value::as_bool);
    let has_grok = full["agents"].as_object().is_some_and(|rows| rows.values().any(|row|
        matches!(row["provider"].as_str(), Some("grok" | "grok_build"))
            && !matches!(row["status"].as_str(), Some("stopped" | "failed" | "removed"))));
    if has_grok && (grok_readable != Some(true) || grok_consistent != Some(true)) {
        if grok_readable == Some(false) || grok_slot.is_none() || grok_slot == Some(&Value::Null) {
            reasons.push("grok_slot_unjudgeable".to_string());
        } else {
            reasons.push("grok_slot_mismatch".to_string());
        }
    }
    reasons
}

pub(super) fn compact_agents(value: Option<&Value>) -> Value {
    let Some(Value::Object(input)) = value else {
        return json!({});
    };
    let mut out = Map::new();
    for (agent_id, agent) in input {
        out.insert(agent_id.clone(), compact_agent_state(agent_id, agent));
    }
    Value::Object(out)
}

/// 0.4.x: agent rows in the slim payload have exactly 4 fields. agent_id
/// is no longer copied in — the map key already carries it. Diagnostic
/// fields (model, tmux_window_present, session_id, captured_via,
/// attribution_confidence, display, interacted) move to `--detail`.
/// `activity` + `last_output_at` are preserved (RM-039-STAT-001).
pub(super) fn compact_agent_state(_agent_id: &str, agent: &Value) -> Value {
    let Some(input) = agent.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    // 0.4.x Phase 1: add `worker_state` (canonical 5-state product
    // surface). `activity` is preserved alongside as the deprecated
    // legacy classifier output (CR R3 same-source contract).
    for key in [
        "status",
        "provider",
        "worker_state",
        "activity",
        "pi_rpc_attach",
        "pending_message_count",
        "last_output_at",
        "stale",
        "stale_reason",
    ] {
        if let Some(value) = input.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(out)
}
