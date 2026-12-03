use super::errors::public_leader_bind_failure;
use crate::cli::guidance::shell_quote;
use serde_json::{Value, json};

const COMPACT_READINESS_KEYS: [&str; 6] = [
    "all_workers_spawned",
    "state",
    "ready",
    "reason",
    "next_action",
    "unhealthy_agents",
];

fn compact_readiness_object(value: Option<&mut Value>) {
    let Some(object) = value.and_then(Value::as_object_mut) else {
        return;
    };
    object.retain(|key, _| COMPACT_READINESS_KEYS.contains(&key.as_str()));
}

pub(crate) fn compact_quick_start_value(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        // Default contract: outcome, error/next action, attach/send, and a
        // short readiness verdict. Diagnostic aliases stay behind --detail.
        object.remove("agent_ids");
        object.remove("dry_run");
        compact_readiness_object(object.get_mut("readiness"));
        compact_readiness_object(object.get_mut("worker_readiness"));
    }
}

pub(super) fn start_capture(
    workspace: &std::path::Path,
    report: &crate::lifecycle::QuickStartReport,
) -> Option<(usize, Vec<String>)> {
    let crate::lifecycle::QuickStartReport::Ready { team, .. } = report else { return None };
    let state = crate::state::persist::load_runtime_state_without_migrations(workspace).ok()?;
    let selected = state.get("teams").and_then(|teams| teams.get(team)).unwrap_or(&state);
    Some(crate::session_capture::interacted_session_capture(selected))
}

pub(super) fn quick_start_value(report: crate::lifecycle::QuickStartReport) -> Value {
    render_quick_start(report, None)
}

pub(super) fn render_quick_start(report: crate::lifecycle::QuickStartReport, capture: Option<(usize, Vec<String>)>) -> Value {
    match report {
        crate::lifecycle::QuickStartReport::Ready {
            session_name,
            launch,
            next_actions,
            attach_commands,
            worker_readiness,
            team,
        } => {
            // BUG-7: never emit bare "ready" while worker tool-load is unverified.
            // The summary string + a structured `worker_readiness` block tell the
            // caller exactly which agents are unhealthy (Degraded) or that the
            // tool-set load has not been confirmed yet (PendingToolLoad).
            let (checked, incomplete_session_capture_agents) = capture.unwrap_or_else(|| {
                let missing = launch.session_capture_incomplete_agents.clone();
                (missing.len(), missing)
            });
            let agent_ids: Vec<_> = launch
                .started
                .iter()
                .map(|agent| agent.agent_id.as_str())
                .chain(launch.contract_started.iter().map(|id| id.as_str()))
                .collect();
            let all_spawned = !agent_ids.is_empty();
            let leader_receiver_attached = launch.leader_receiver_attached;
            let capture_incomplete = !incomplete_session_capture_agents.is_empty();
            let all_workers_spawned = all_spawned;
            let attached_receiver = leader_receiver_attached;
            let all_attached_receiver = leader_receiver_attached;
            let (summary, ok, mut readiness_json) = match &worker_readiness {
                crate::lifecycle::QuickStartReadiness::Degraded { unhealthy_agents } => (
                    format!(
                        "quick-start degraded: {}; unhealthy: {}",
                        session_name.as_str(),
                        unhealthy_agents.join(",")
                    ),
                    false,
                    json!({
                        "reason": "worker_unhealthy",
                        "all_spawned": all_spawned,
                        "all_workers_spawned": all_workers_spawned,
                        "all_attached_receiver": all_attached_receiver,
                        "attached_receiver": attached_receiver,
                        "leader_receiver_attached": leader_receiver_attached,
                        "ready": all_spawned && all_attached_receiver && !capture_incomplete,
                        "state": "degraded",
                        "session_capture_incomplete": capture_incomplete,
                        "incomplete_session_capture_agents": incomplete_session_capture_agents.clone(),
                        "pending_session_agent_ids": incomplete_session_capture_agents,
                        "unhealthy_agents": unhealthy_agents,
                    }),
                ),
                crate::lifecycle::QuickStartReadiness::PendingToolLoad => {
                    if capture_incomplete {
                        (
                            format!(
                                "quick-start pending: {}; provider session capture incomplete",
                                session_name.as_str()
                            ),
                            false,
                            json!({
                                "all_spawned": all_spawned,
                                "all_workers_spawned": all_workers_spawned,
                                "all_attached_receiver": all_attached_receiver,
                                "attached_receiver": attached_receiver,
                                "leader_receiver_attached": leader_receiver_attached,
                                "ready": all_spawned && all_attached_receiver && !capture_incomplete,
                                "state": "session_capture_incomplete",
                                "session_capture_incomplete": capture_incomplete,
                                "incomplete_session_capture_agents": incomplete_session_capture_agents.clone(),
                                "pending_session_agent_ids": incomplete_session_capture_agents,
                                "reason": "provider session capture is incomplete; restart is not yet resume-safe",
                            }),
                        )
                    } else if launch.leader_receiver_attached {
                        (
                            format!(
                                "team started; leader bound; send a task next (worker tool load unverified): {}",
                                session_name.as_str()
                            ),
                            all_spawned && all_attached_receiver && !capture_incomplete,
                            json!({
                                "all_spawned": all_spawned,
                                "all_workers_spawned": all_workers_spawned,
                                "all_attached_receiver": all_attached_receiver,
                                "attached_receiver": attached_receiver,
                                "leader_receiver_attached": leader_receiver_attached,
                                "ready": all_spawned && all_attached_receiver && !capture_incomplete,
                                "state": "pending_tool_load",
                                "session_capture_incomplete": capture_incomplete,
                                "incomplete_session_capture_agents": incomplete_session_capture_agents.clone(),
                                "pending_session_agent_ids": incomplete_session_capture_agents,
                                "reason": "team started; leader bound; send a task next (worker tool load unverified)",
                            }),
                        )
                    } else {
                        let (state, reason, next_action) = public_leader_bind_failure(
                            launch.leader_bind_stage.as_deref(),
                            launch.leader_bind_reason.as_deref(),
                            all_spawned,
                        );
                        let mut readiness = json!({
                            "all_spawned": all_spawned,
                            "all_workers_spawned": all_workers_spawned,
                            "all_attached_receiver": all_attached_receiver,
                            "attached_receiver": attached_receiver,
                            "leader_receiver_attached": leader_receiver_attached,
                            "ready": false,
                            "state": state,
                            "session_capture_incomplete": capture_incomplete,
                            "incomplete_session_capture_agents": incomplete_session_capture_agents.clone(),
                            "pending_session_agent_ids": incomplete_session_capture_agents,
                            "reason": reason,
                        });
                        if let Some(next_action) = next_action {
                            if let Some(object) = readiness.as_object_mut() {
                                object.insert("next_action".to_string(), json!(next_action));
                            }
                        }
                        (
                            format!(
                                "quick-start degraded: {}; {reason}",
                                session_name.as_str()
                            ),
                            false,
                            readiness,
                        )
                    }
                }
            };
            let complete = (checked != 0).then_some(!capture_incomplete);
            readiness_json["session_capture_checked"] = json!(checked);
            readiness_json["session_capture"] = json!(match complete {
                None => "not_applicable",
                Some(true) => "complete",
                Some(false) => "incomplete",
            });
            readiness_json["session_capture_complete"] = json!(complete);
            readiness_json["all_resumable_have_session"] = json!(complete);
            readiness_json["all_resumable_agents_have_sessions"] = json!(complete);
            json!({
                "ok": ok,
                "start_mode": "fresh",
                "summary": summary,
                "status": readiness_json.get("state").cloned().unwrap_or(Value::Null),
                "reason": readiness_json.get("reason").cloned().unwrap_or(Value::Null),
                "ready": readiness_json.get("ready").cloned().unwrap_or(Value::Bool(false)),
                "session_name": session_name.as_str(),
                "team": team,
                "agent_ids": agent_ids,
                "dry_run": launch.dry_run,
                "next_actions": next_actions,
                "attach_commands": attach_commands,
                "reminder": crate::cli::QUICK_START_REMINDER,
                "readiness": readiness_json.clone(),
                "worker_readiness": readiness_json,
                "effects": {"worker_panes_started": agent_ids, "coordinator_start": "not_required"},
            })
        }
        crate::lifecycle::QuickStartReport::Partial {
            workspace, session_name, launch, team, error, coordinator_state,
        } => {
            let agents: Vec<_> = launch.started.iter().map(|agent| agent.agent_id.as_str())
                .chain(launch.contract_started.iter().map(|id| id.as_str())).collect();
            let recovery = format!(
                "team-agent doctor --workspace {} --team {} --json; inspect confirmed effects before any retry; no automatic rollback is claimed",
                shell_quote(&workspace.to_string_lossy()), shell_quote(&team),
            );
            json!({
                "ok": false, "status": "partial", "phase": "post_spawn",
                "workspace": workspace, "team": team, "session_name": session_name.as_str(),
                "error": crate::redaction::redact_external_text(&error),
                "effects": {"worker_panes_started": agents, "coordinator_start": coordinator_state},
                "last_confirmed_effect": if agents.is_empty() {Value::Null} else {json!("worker_panes_started")},
                "current_state": "unknown", "recovery": recovery,
            })
        }
        crate::lifecycle::QuickStartReport::ExistingRuntime {
            team,
            session_name,
            state_path,
            next_actions,
            attach_commands,
            agent_ids,
        } => json!({
            "ok": false,
            "status": "existing_runtime",
            "reason": "team already has runtime state; use restart",
            "summary": "existing runtime",
            "team": team,
            "agent_ids": agent_ids,
            "session_name": session_name.map(|s| s.as_str().to_string()),
            "state_path": state_path.map(|p| p.to_string_lossy().to_string()),
            "next_actions": next_actions,
            "attach_commands": attach_commands,
            "reminder": crate::cli::QUICK_START_REMINDER,
        }),
        crate::lifecycle::QuickStartReport::PreflightBlocked {
            summary,
            blockers,
            next_actions,
            attach_commands,
        } => json!({
            "ok": false,
            "status": "preflight_blocked",
            "reason": "quick-start preflight blocked",
            "effects": {"worker_panes_started": [], "coordinator_start": "not_attempted"},
            "summary": summary,
            "blockers": blockers,
            "next_actions": next_actions,
            "attach_commands": attach_commands,
            "reminder": crate::cli::QUICK_START_REMINDER,
        }),
    }
}
