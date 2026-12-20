use std::path::Path;
use crate::cli::types::CliError;
use serde_json::{Value, json};

pub(super) fn stop_status_wire(status: crate::coordinator::StopOutcome) -> &'static str {
    match status {
        crate::coordinator::StopOutcome::Missing => "missing",
        crate::coordinator::StopOutcome::InvalidPidRemoved => "invalid_pid_removed",
        crate::coordinator::StopOutcome::NotOwned => "not_owned",
        crate::coordinator::StopOutcome::KillFailed => "kill_failed",
        crate::coordinator::StopOutcome::Stopped => "stopped",
    }
}

/// Protecting an anchor of any team is mandatory; only the selected team's
/// own managed leader qualifies its spared session for a clean stop.
pub(super) fn only_own_leader_spared(
    state: &Value,
    transport: &dyn crate::transport::Transport,
    session: &crate::transport::SessionName,
    protected: &std::collections::BTreeSet<String>,
    before: &[crate::transport::PaneInfo],
    closed_panes: &std::collections::BTreeSet<String>,
) -> bool {
    let selected = crate::state::projection::compact_team_state(state);
    let own = super::shutdown_anchor::observed_leader_anchor_pane_ids(
        &selected, transport.tmux_endpoint().as_deref(), before,
    );
    if before.iter().any(|p| p.session == *session && protected.contains(p.pane_id.as_str())
        && !own.contains(p.pane_id.as_str())) {
        return false;
    }
    let Ok(mut after) = transport.list_targets() else { return false };
    if !after.iter().any(|p| p.session == *session && own.contains(p.pane_id.as_str())) {
        return false;
    }
    // A native stop can leave the leader alone in the worker's named window.
    // Exclude its pane before matching windows, not after choosing a match.
    after.retain(|p| !own.contains(p.pane_id.as_str()) && !closed_panes.contains(p.pane_id.as_str()));
    super::shutdown_anchor::collect_session_worker_panes(
        &selected, session.as_str(), &Default::default(), &after,
    ).is_empty()
}

pub(super) fn project_worker_stops(
    workspace: &Path,
    state: &mut Value,
    clean_stop: bool,
    scoped: bool,
    native_receipts: &[Value],
    killed_worker_panes: &std::collections::BTreeSet<(String, u32)>,
) -> Result<(Vec<String>, Vec<String>), CliError> {
    let mut partial_worker_stops = Vec::new();
    let mut scoped_stops = Vec::new();
    if clean_stop {
        let mut rpc_ids = Vec::new();
        for (id, row) in state["agents"].as_object().into_iter().flatten() {
            if row["status"] != "running" {
                continue;
            }
            if scoped {
                scoped_stops.push(id.clone());
            }
            if row["pi_rpc"].is_object() {
                rpc_ids.push(id.clone());
            }
        }
        mark_agents_stopped(state);
        if !rpc_ids.is_empty() {
            publish_stops(workspace, state, &rpc_ids)?;
        }
    } else if let Some(stops) =
        mark_confirmed_worker_stops(state, native_receipts, killed_worker_panes)
    {
        // An unclean spare must retain its live seat registrations.
        publish_stops(workspace, state, &stops)?;
        partial_worker_stops = stops;
    }
    Ok((partial_worker_stops, scoped_stops))
}

fn publish_stops(workspace: &Path, state: &mut Value, stopped: &[String]) -> Result<(), CliError> {
    let key = crate::state::projection::team_state_key(state);
    let ids = stopped.iter().map(String::as_str).collect::<Vec<_>>();
    crate::station::projection::publish(workspace, state, &key, &ids)
        .map_err(crate::state::StateError::SaveConflict)?;
    for id in ids {
        if state["teams"][&key]["agents"][id].is_object() {
            state["teams"][&key]["agents"][id] = state["agents"][id].clone();
        }
    }
    Ok(())
}

pub(super) fn mark_agents_stopped(state: &mut Value) {
    let Some(agents) = state.get_mut("agents").and_then(Value::as_object_mut) else {
        return;
    };
    // ShutdownTeam is status-only: retain the incarnation tuple in both
    // projections. Observation proves it gone; the next authorized start
    // replaces PID and birth together without widening shutdown authority.
    for agent in agents.values_mut() {
        if let Some(obj) = agent.as_object_mut() {
            obj.insert("status".to_string(), json!("stopped"));
            obj.remove("pi_rpc");
        }
    }
}

/// None means no stop evidence; Some(empty) still goes through station publication.
pub(super) fn mark_confirmed_worker_stops(
    state: &mut Value,
    native_receipts: &[Value],
    killed_worker_panes: &std::collections::BTreeSet<(String, u32)>,
) -> Option<Vec<String>> {
    let stopped_native: std::collections::BTreeMap<_, _> = native_receipts.iter().filter_map(|receipt| {
        let committed_now = match receipt["status"].as_str()? {
            "stopped" if receipt["outcome"] == "Committed" => true,
            "already_stopped" => false,
            _ => return None,
        };
        Some((receipt["agent_id"].as_str()?, committed_now))
    }).collect();
    if killed_worker_panes.is_empty() && stopped_native.is_empty() {
        return None;
    }
    let mut partial_worker_stops = Vec::new();
    // One refused native seat must not erase the outcomes of confirmed
    // sibling closes. Fence both the actual pane/PID effect and its death.
    if let Some(agents) = state["agents"].as_object_mut() {
        for (id, row) in agents {
            let pid = crate::lifecycle::carrier::pane_pid(row);
            let confirmed = if let Some(&committed_now) = stopped_native.get(id.as_str()) {
                if !committed_now && row["status"] == "stopped" { continue; }
                // Only a fresh native close proves absence without a recorded PID.
                // Repair an earlier close only after confirming its carrier is gone.
                pid.map_or(committed_now && row["pane_pid"].is_null(),
                    |pid| crate::lifecycle::carrier::observe(row, pid).state.gone())
            } else {
                #[cfg(unix)]
                if crate::contract_runtime::framework::is_contract(row) { continue; }
                let Some(pid) = pid else { continue; };
                row["pane_id"].as_str().is_some_and(|pane| killed_worker_panes.contains(&(pane.to_owned(), pid)))
                    && crate::lifecycle::carrier::observe(row, pid).state.gone()
            };
            if confirmed {
                row["status"] = json!("stopped");
                if let Some(obj) = row.as_object_mut() {
                    obj.remove("pi_rpc");
                }
                partial_worker_stops.push(id.clone());
            }
        }
    }
    Some(partial_worker_stops)
}

pub(super) fn coordinator_stop_reason_for_shutdown(
    workspace: &Path,
    team: Option<&str>,
    selected_state: &Value,
) -> Result<&'static str, CliError> {
    let Some(requested_team) = team.filter(|team| !team.is_empty()) else {
        return Ok("bare_shutdown");
    };
    let stopped_key = selected_state
        .get("active_team_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .unwrap_or(requested_team);
    let raw = crate::state::persist::load_runtime_state(workspace)?;
    let live_sibling = raw
        .get("teams")
        .and_then(Value::as_object)
        .is_some_and(|teams| {
            teams
                .iter()
                .any(|(key, team)| key.as_str() != stopped_key && team_has_running_agent(team))
        });
    if live_sibling {
        Ok("scoped_live_sibling_present")
    } else {
        Ok("scoped_last_live_team")
    }
}

pub(super) fn mark_matching_session_teams_stopped(
    state: &mut Value,
    session_name: Option<&crate::transport::SessionName>,
    stamp_team_shutdown: bool,
    team_shutdown_status: &str,
) -> Vec<String> {
    let Some(session_name) = session_name.map(crate::transport::SessionName::as_str) else {
        return Vec::new();
    };
    let Some(teams) = state.get_mut("teams").and_then(Value::as_object_mut) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, team) in teams.iter_mut() {
        let matches = team
            .get("session_name")
            .and_then(Value::as_str)
            .is_some_and(|session| session == session_name);
        if matches {
            mark_agents_stopped(team);
            // 0.5.26 (§7.2): 只在 session_killed && !verification_degraded
            // 时把 team 自身标成 shutdown,degraded 保留 null 让 diagnose
            // 走 dirty state。
            if stamp_team_shutdown {
                if let Some(team_obj) = team.as_object_mut() {
                    team_obj.insert("status".to_string(), json!(team_shutdown_status));
                }
            }
            out.push(key.clone());
        }
    }
    out
}

/// 0.5.26 (`.team/artifacts/stale-team-saveconflict-locate.md` §7.2) /
/// 0.5.27 (`.team/artifacts/0526-supermarket-shutdown-status-real-fail-locate.md` §5.1):
/// scoped shutdown 只有一队,`state.active_team_key` 指向被关的那队;
/// 只在 session_killed && !verification_degraded 时被调用。
///
/// 同时 stamp 顶层 `state["status"]` 与 `teams[active_key]["status"]`:
/// scoped 关队走 `save_team_scoped_state`,反写盘的源是 `compact(top-level)`
/// (见 `state/persist.rs::save_team_scoped_state` +
/// `projection::compact_team_state`),只标 nested 会被顶层视图 clobber 丢盘。
/// 保留 nested 写入以维持同 tick 内的 in-memory 一致(其他 read-back 立即看到)。
pub(super) fn mark_active_team_shutdown(state: &mut Value, status: &str) {
    let Some(active_key) = state
        .get("active_team_key")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    if let Some(obj) = state.as_object_mut() {
        obj.insert("status".to_string(), json!(status));
    }
    let Some(teams) = state.get_mut("teams").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(team_obj) = teams.get_mut(&active_key).and_then(Value::as_object_mut) {
        team_obj.insert("status".to_string(), json!(status));
    }
}

pub(super) fn promote_live_sibling_after_scoped_shutdown(
    workspace: &Path,
    stopped_state: &Value,
) -> Result<(), CliError> {
    let stopped_key = stopped_state
        .get("active_team_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty());
    let Some(stopped_key) = stopped_key else {
        return Ok(());
    };
    let raw = crate::state::persist::load_runtime_state(workspace)?;
    let active = raw
        .get("active_team_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    if active != stopped_key {
        return Ok(());
    }
    let Some((next_key, _)) = raw
        .get("teams")
        .and_then(Value::as_object)
        .and_then(|teams| {
            teams
                .iter()
                .find(|(key, team)| key.as_str() != stopped_key && team_has_running_agent(team))
        })
    else {
        return Ok(());
    };
    let promoted = crate::state::projection::project_top_level_view(&raw, next_key);
    crate::state::repository::StateRepository::new(workspace).save(
        crate::state::repository::StateWriteIntent::PromoteLiveSiblingAfterShutdown,
        &promoted,
    )?;
    Ok(())
}

fn team_has_running_agent(team: &Value) -> bool {
    team.get("agents")
        .and_then(Value::as_object)
        .is_some_and(|agents| {
            agents
                .values()
                .any(|agent| agent.get("status").and_then(Value::as_str) == Some("running"))
        })
}
