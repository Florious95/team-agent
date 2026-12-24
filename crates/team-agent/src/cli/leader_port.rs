#![deny(dead_code, unused_imports, unused_variables)]

use crate::cli::CliError;
use crate::model::ids::TeamKey;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

///
/// `runtime.claim_leader(...)` 的 CLI `--json` 投影(`cmd_claim_leader`;含 inbox_hint)。
pub fn claim_leader(
    workspace: &Path,
    team: Option<&str>,
    confirm: bool,
) -> Result<Value, CliError> {
    let state = crate::state::persist::load_runtime_state_without_migrations(workspace)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let Some(team_id) = resolve_owner_team_id(&state, team) else {
        return Ok(json!({
            "ok": false,
            "status": "refused",
            "reason": "team_target_unresolved",
            "team": team.unwrap_or(""),
            "hint": "specify an active team id",
        }));
    };
    if crate::state::node_owner::caller().is_some() {
        let selected = crate::state::selector::resolve_active_team_readonly(
            workspace, team, crate::state::selector::SelectorMode::RuntimeOnly)?;
        return crate::leader::lease::claim_node(&selected, confirm)
            .map_err(|error| CliError::Runtime(error.to_string()));
    }
    if !positive_caller_pane_env_present() {
        let bind = crate::leader::bind_owner_from_caller_pane(workspace, &team_id, None)
            .map_err(|e| CliError::Runtime(e.to_string()))?;
        if !bind.ok {
            return Ok(owner_bind_refusal_value(bind));
        }
        return Ok(owner_bind_value(bind));
    }
    let explicit_team = team.filter(|key| !key.is_empty()).map(|_| team_id.as_str());
    let result = crate::leader::claim_leader(workspace, explicit_team, confirm)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let resolved_team = result.resolved_team.clone().unwrap_or(team_id);
    let resolved_team = Some(resolved_team.as_str());
    let mut value = lease_value(result);
    insert_resolved_team(&mut value, team, resolved_team);
    append_team_session_ready(workspace, resolved_team, &mut value);
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        emit_topology_convergence_event(
            workspace,
            resolved_team,
            "claim-leader",
            &value,
        );
        register_after_binding_success(
            workspace,
            resolved_team,
            "claim-leader",
            &mut value,
        );
    }
    Ok(value)
}


/// E7 (0.5.9 host-leader-registry-design §14 step 3): after a
/// canonical binding command succeeds, write a derived discovery
/// entry to `~/.team-agent/leaders`. Registry write failure is
/// **never** a binding failure — we only append `leader_registry`
/// status to the JSON response so operators can see the degradation.
///
/// The receiver payload is read from the JUST-persisted runtime
/// state so we capture the canonical fields (pane_id, socket,
/// owner_epoch) after the lease writers finished.
fn register_after_binding_success(
    workspace: &Path,
    team: Option<&str>,
    source: &str,
    response: &mut Value,
) {
    let Some(outcome) = crate::leader::registry::register_binding_from_state_best_effort(
        workspace, team, source,
    ) else {
        return;
    };
    if let Some(obj) = response.as_object_mut() {
        obj.insert("leader_registry".to_string(), outcome.response_json());
    }
}

fn emit_topology_convergence_event(
    workspace: &Path,
    team: Option<&str>,
    source: &str,
    response: &Value,
) {
    let Some(convergence) = response.get("topology_convergence") else {
        return;
    };
    if convergence.get("status").and_then(Value::as_str) != Some("converged") {
        return;
    }
    let team_id = team
        .filter(|team| !team.is_empty())
        .map(str::to_string)
        .or_else(|| {
            crate::state::persist::load_runtime_state(workspace)
                .ok()
                .map(|state| crate::state::projection::team_state_key(&state))
        })
        .unwrap_or_else(|| "current".to_string());
    let event_log = crate::event_log::EventLog::new(workspace);
    let _ = event_log.write(
        "leader_receiver.tmux_endpoint_converged",
        json!({
            "team_id": team_id,
            "old_tmux_endpoint": convergence.get("old_tmux_endpoint").cloned().unwrap_or(Value::Null),
            "new_tmux_endpoint": convergence.get("new_tmux_endpoint").cloned().unwrap_or(Value::Null),
            "source": source,
            "reason": convergence.get("reason").and_then(Value::as_str).unwrap_or("old_endpoint_dead"),
            "owner_epoch": convergence.get("owner_epoch").cloned().unwrap_or(Value::Null),
            "persisted": convergence.get("persisted").cloned().unwrap_or(Value::Bool(false)),
            "checked_paths": convergence.get("checked_paths").cloned().unwrap_or_else(|| json!([])),
            "team_session_ready": response.get("team_session_ready").cloned().unwrap_or(Value::Null),
        }),
    );
}

///
/// E7 GC hook: called from shutdown/unbind success paths.
pub(crate) fn unregister_after_shutdown_success(
    workspace: &Path,
    team: Option<&str>,
) -> Option<PathBuf> {
    let team_key = team
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| {
            crate::state::persist::load_runtime_state(workspace)
                .ok()
                .map(|s| crate::state::projection::team_state_key(&s))
        })?;
    let path = crate::leader::registry::unregister_entry(workspace, &team_key)?;
    let event_log = crate::event_log::EventLog::new(workspace);
    let _ = event_log.write(
        crate::leader::registry::EVENT_UNREGISTERED,
        json!({
            "path": path.display().to_string(),
            "team_key": team_key,
        }),
    );
    Some(path)
}

fn owner_bind_value(result: crate::leader::OwnerBindResult) -> Value {
    json!({
        "ok": result.ok,
        "status": if result.ok { "claimed" } else { "refused" },
        "reason": result.reason.map(lease_reason_wire),
        "caller_pane_id": result.caller_pane_id.as_str(),
        "caller_current_command": result.caller_current_command,
        "team_id": result.team_id.as_str(),
        "hint": result.hint,
    })
}

fn owner_bind_refusal_value(result: crate::leader::OwnerBindResult) -> Value {
    json!({
        "ok": false,
        "status": "refused",
        "reason": result.reason.map(lease_reason_wire),
        "caller_pane_id": result.caller_pane_id.as_str(),
        "caller_current_command": result.caller_current_command,
        "hint": result.hint,
    })
}

fn resolve_owner_team_id(state: &Value, team: Option<&str>) -> Option<TeamKey> {
    match team.filter(|t| !t.is_empty()) {
        Some(team_id) => {
            match crate::state::projection::resolve_owner_team_id(state, team_id) {
                crate::state::projection::OwnerTeamResolution::Canonical(key)
                | crate::state::projection::OwnerTeamResolution::LegacyAlias {
                    canonical: key,
                    ..
                } => Some(TeamKey::new(key)),
                crate::state::projection::OwnerTeamResolution::Unresolved { .. }
                | crate::state::projection::OwnerTeamResolution::Ambiguous { .. } => None,
            }
        }
        None => Some(TeamKey::new(active_or_derived_team_key(state))),
    }
}

fn active_or_derived_team_key(state: &Value) -> String {
    state
        .get("active_team_key")
        .and_then(Value::as_str)
        .filter(|team| !team.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::state::projection::team_state_key(state))
}

fn append_team_session_ready(workspace: &Path, team: Option<&str>, response: &mut Value) {
    let Some(obj) = response.as_object_mut() else {
        return;
    };
    let Some(convergence) = obj.get("topology_convergence") else {
        return;
    };
    if convergence.get("status").and_then(Value::as_str) != Some("converged") {
        return;
    }
    let Some(endpoint) = convergence
        .get("new_tmux_endpoint")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.is_empty())
    else {
        obj.insert("team_session_ready".to_string(), Value::Null);
        return;
    };
    let session_name = crate::state::persist::load_runtime_state_without_migrations(workspace)
        .ok()
        .and_then(|state| target_team_session_name(&state, team));
    let ready = session_name
        .as_deref()
        .and_then(|session| crate::topology::team_session_ready_on_endpoint(endpoint, session));
    obj.insert(
        "team_session_ready".to_string(),
        ready.map(Value::Bool).unwrap_or(Value::Null),
    );
}

fn target_team_session_name(state: &Value, team: Option<&str>) -> Option<String> {
    team.and_then(|team| {
        state
            .get("teams")
            .and_then(Value::as_object)
            .and_then(|teams| teams.get(team))
    })
    .and_then(|team_state| team_state.get("session_name"))
    .and_then(Value::as_str)
    .filter(|session| !session.is_empty())
    .or_else(|| state.get("session_name").and_then(Value::as_str))
    .filter(|session| !session.is_empty())
    .map(str::to_string)
}


fn insert_resolved_team(value: &mut Value, requested: Option<&str>, resolved: Option<&str>) {
    let (Some(requested), Some(resolved)) =
        (requested.filter(|team| !team.is_empty()), resolved)
    else {
        return;
    };
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    obj.insert("requested_team".to_string(), json!(requested));
    obj.insert("resolved_team".to_string(), json!(resolved));
}

fn positive_caller_pane_env_present() -> bool {
    std::env::var("TMUX_PANE")
        .ok()
        .is_some_and(|pane| !pane.is_empty())

}



pub(crate) fn compact_lease_value(value: &mut Value) {
    let topology_status = value
        .get("topology_convergence")
        .and_then(|topology| topology.get("status"))
        .cloned();
    // A live worker endpoint need not move for the leader binding to be refreshed.
    // Keep topology diagnostics in --detail, not as a false claim failure.
    if value.get("ok").and_then(Value::as_bool) != Some(true) && value.get("reason").is_none() {
        if let Some(status) = topology_status {
            if status.as_str() != Some("converged") {
                value["reason"] = status;
            }
        }
    }
    if let Some(obj) = value.as_object_mut() {
        for key in [
            "owner_epoch",
            "leader_receiver",
            "team_owner",
            "topology_convergence",
            "leader_registry",
        ] {
            obj.remove(key);
        }
    }
}

fn lease_value(result: crate::leader::LeaseResult) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("ok".to_string(), json!(result.ok));
    out.insert(
        "status".to_string(),
        json!(lease_status_wire(result.status)),
    );
    if let Some(team) = result.resolved_team {
        out.insert("resolved_team".to_string(), json!(team.as_str()));
    }
    if let Some(reason) = result.reason {
        out.insert("reason".to_string(), json!(lease_reason_wire(reason)));
    }
    if let Some(action) = result.action {
        out.insert("action".to_string(), json!(action));
    }
    if let Some(epoch) = result.owner_epoch {
        out.insert("owner_epoch".to_string(), json!(epoch.0));
    }
    if let Some(pane) = result.bound_pane_id {
        out.insert("bound_pane_id".to_string(), json!(pane.as_str()));
    }
    if let Some(receiver) = result.receiver {
        out.insert(
            "leader_receiver".to_string(),
            serde_json::to_value(receiver).unwrap_or(Value::Null),
        );
    }
    if let Some(owner) = result.owner {
        out.insert(
            "team_owner".to_string(),
            serde_json::to_value(owner).unwrap_or(Value::Null),
        );
    }
    if let Some(topology_convergence) = result.topology_convergence {
        out.insert("topology_convergence".to_string(), topology_convergence);
    }
    if let Some(attach_window_failures) = result.attach_window_failures {
        out.insert("attach_window_failures".to_string(), attach_window_failures);
    }
    Value::Object(out)
}




fn lease_status_wire(status: crate::leader::LeaseStatus) -> &'static str {
    match status {
        crate::leader::LeaseStatus::AlreadyBound => "already_bound",
        crate::leader::LeaseStatus::Claimed => "claimed",
        crate::leader::LeaseStatus::Refused => "refused",
        crate::leader::LeaseStatus::DryRun => "dry_run",
    }
}

fn lease_reason_wire(reason: crate::leader::LeaseReason) -> &'static str {
    match reason {
        crate::leader::LeaseReason::VacantAcquired => "vacant_acquired",
        crate::leader::LeaseReason::PreviousOwnerPaneDead => "previous_owner_pane_dead",
        crate::leader::LeaseReason::ConfirmedTakeover => "confirmed_takeover",
        crate::leader::LeaseReason::PreviousOwnerAliveRefused => "previous_owner_alive_refused",
        crate::leader::LeaseReason::OwnerEpochAdvanced => "owner_epoch_advanced",
        crate::leader::LeaseReason::ForceConfirmRequired => "force_confirm_required",
        crate::leader::LeaseReason::CallerNotLeaderShaped => "caller_not_leader_shaped",
        crate::leader::LeaseReason::CallerPaneNotLive => "caller_pane_not_live",
        crate::leader::LeaseReason::CallerCwdMismatch => "caller_cwd_mismatch",
        crate::leader::LeaseReason::NotInTmuxPane => "not_in_tmux_pane",
        crate::leader::LeaseReason::CallerPaneMissing => "caller_pane_missing",
    }
}
