use super::errors::dirty_topology_next_actions;
use std::path::Path;
use serde_json::{Value, json};

pub(crate) fn compact_restart_value(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        // Coordinator internals remain available only through --detail;
        // outcome, failed-agent errors, attach commands and next actions
        // stay in the default receipt.
        object.remove("coordinator");
    }
}

pub(super) fn append_restart_binding_guidance(value: &mut Value, workspace: &Path, team: Option<&str>) {
    if value.get("leader_bind_ok").and_then(Value::as_bool) != Some(false) { return; }
    let action = crate::cli::leader_claim_action(workspace, team);
    let reason = value.get("leader_bind_reason").cloned().unwrap_or(json!("leader_receiver_unbound"));
    value["warnings"] = json!([{
        "code": reason,
        "message": "Leader live delivery is unbound. Run the claim command from the actual leader pane; do not restart already-running workers or replay prior messages.",
        "action": action,
    }]);
    if let Some(actions) = value.get_mut("next_actions").and_then(Value::as_array_mut) {
        actions.push(json!(action));
    }
}

pub fn restart_value(report: crate::lifecycle::RestartReport, team: Option<&str>) -> Value {
    match report {
        crate::lifecycle::RestartReport::Restarted {
            session_name,
            agents,
            coordinator_started,
            coordinator,
            next_actions,
            attach_commands,
            attach_window_failures,
            leader_bind_ok,
            leader_bind_reason,
        } => {
            // Binding is optional presentation; actual ownership refusals still fail closed.
            let ok = !matches!(leader_bind_reason.as_deref(), Some(
                "owner_conflict" | "previous_owner_alive_refused" |
                "force_confirm_required" | "caller_not_leader_shaped"
            ));
            let mut value = json!({
                "ok": ok,
                "status": if !ok { "restarted_binding_incomplete" } else if leader_bind_ok { "restarted" } else { "restarted_binding_pending" },
                "leader_bind_ok": leader_bind_ok,
                "session_name": session_name.as_str(),
                "agents": agents.iter().map(|a| a.agent_id.as_str()).collect::<Vec<_>>(),
                "coordinator_started": coordinator_started,
                "coordinator": crate::lifecycle::coordinator_start_summary_value(&coordinator),
                "next_actions": next_actions,
                "attach_commands": attach_commands,
                "reminder": crate::cli::QUICK_START_REMINDER,
            });
            if let Some(debt) = attach_window_failures {
                value["attach_window_failures"] = debt;
            }
            if let Some(reason) = leader_bind_reason {
                value["leader_bind_reason"] = json!(reason);
                value["reason"] = json!(reason);
            }
            value
        }
        crate::lifecycle::RestartReport::Partial {
            session_name,
            agents,
            failed_agents,
            coordinator_started,
            coordinator,
            next_actions,
            attach_commands,
            attach_window_failures,
            leader_bind_ok,
            leader_bind_reason,
        } => {
            let mut value = json!({
                "ok": false,
                "status": "partial",
                "reason": "restart_agent_failed",
                "leader_bind_ok": leader_bind_ok,
                "session_name": session_name.as_str(),
                "agents": agents.iter().map(|a| a.agent_id.as_str()).collect::<Vec<_>>(),
                "failed_agents": failed_agents.iter().map(|failure| json!({
                    "agent_id": failure.agent_id.as_str(),
                    "restart_mode": failure.restart_mode,
                    "decision": failure.decision,
                    "session_id": failure.session_id.as_ref().map(|session| session.as_str()),
                    "phase": failure.phase,
                    "error": failure.error,
                    "action": format!(
                        "inspect worker {} output; with approval to discard its session use `team-agent agent reset {} --discard-session`, or permit legal fresh fallback with `team-agent restart --session auto`",
                        failure.agent_id,
                        failure.agent_id
                    ),
                    "log": format!(
                        ".team/logs/coordinator.log and .team/runtime/{} agent={}",
                        crate::state::persist::RUNTIME_STATE_FILENAME, failure.agent_id
                    ),
                })).collect::<Vec<_>>(),
                "coordinator_started": coordinator_started,
                "coordinator": crate::lifecycle::coordinator_start_summary_value(&coordinator),
                "next_actions": next_actions,
                "attach_commands": attach_commands,
                "reminder": crate::cli::QUICK_START_REMINDER,
            });
            if let Some(debt) = attach_window_failures {
                value["attach_window_failures"] = debt;
            }
            if !leader_bind_ok {
                value["ok"] = json!(false);
                value["status"] = json!("partial_binding_incomplete");
            }
            if let Some(reason) = leader_bind_reason {
                value["leader_bind_reason"] = json!(reason);
            }
            value
        }
        crate::lifecycle::RestartReport::Failed {
            session_name,
            failed_agents,
            next_actions,
            attach_commands,
        } => json!({
            "ok": false,
            "status": "failed",
            "reason": "restart_all_agents_failed",
            "session_name": session_name.as_str(),
            "agents": [],
            "failed_agents": failed_agents.iter().map(|failure| json!({
                "agent_id": failure.agent_id.as_str(),
                "restart_mode": failure.restart_mode,
                "decision": failure.decision,
                "session_id": failure.session_id.as_ref().map(|session| session.as_str()),
                "phase": failure.phase,
                "error": failure.error,
                "action": format!(
                    "inspect worker {} output; with approval to discard its session use `team-agent agent reset {} --discard-session`, or permit legal fresh fallback with `team-agent restart --session auto`",
                    failure.agent_id,
                    failure.agent_id
                ),
                "log": format!(
                    ".team/logs/coordinator.log and .team/runtime/{} agent={}",
                    crate::state::persist::RUNTIME_STATE_FILENAME, failure.agent_id
                ),
            })).collect::<Vec<_>>(),
            "next_actions": next_actions,
            "attach_commands": attach_commands,
            "reminder": crate::cli::QUICK_START_REMINDER,
        }),
        crate::lifecycle::RestartReport::RefusedResumeAtomicity {
            unresumable,
            allow_fresh,
            error,
        } => {
            // Unit 5 + Layer 2 wire-through (leader directive 2026-06-22):
            // `unresumable` JSON shape is now `[{agent_id, reason,
            // session_id?, checked_paths?, recovery_hint?}, ...]` so the
            // structured refusal class is visible to CLI consumers. The
            // legacy string-array shape (single agent_id per entry) is
            // available under `unresumable_ids` for tooling that still
            // wants the cheap list.
            let unresumable_detail: Vec<Value> = unresumable
                .iter()
                .map(|w| {
                    let mut entry = serde_json::Map::new();
                    entry.insert(
                        "agent_id".to_string(),
                        json!(w.agent_id.as_str()),
                    );
                    // Prefer the structured wire string when the
                    // ResumeRefusalReason enum is populated; fall back
                    // to the legacy free-form `reason` otherwise.
                    let reason_wire = w
                        .refusal_reason
                        .as_ref()
                        .map(|r| r.wire().to_string())
                        .unwrap_or_else(|| w.reason.clone());
                    entry.insert("reason".to_string(), json!(reason_wire));
                    if let Some(sid) = &w.session_id {
                        entry.insert(
                            "session_id".to_string(),
                            json!(sid.as_str()),
                        );
                    }
                    if let Some(reason) = &w.refusal_reason {
                        if let crate::provider::session::ResumeRefusalReason::SessionBackingStoreMissing {
                            checked_paths,
                            recovery_hint,
                        } = reason
                        {
                            if !checked_paths.is_empty() {
                                entry.insert(
                                    "checked_paths".to_string(),
                                    json!(checked_paths
                                        .iter()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .collect::<Vec<_>>()),
                                );
                            }
                            if let Some(hint) = recovery_hint {
                                let mut h = serde_json::Map::new();
                                h.insert(
                                    "provider".to_string(),
                                    json!(hint.provider),
                                );
                                if let Some(name) = &hint.provider_session_name_hint {
                                    h.insert("name".to_string(), json!(name));
                                }
                                if let Some(cwd) = &hint.spawn_cwd {
                                    h.insert(
                                        "spawn_cwd".to_string(),
                                        json!(cwd.to_string_lossy()),
                                    );
                                }
                                h.insert(
                                    "picker_hint".to_string(),
                                    json!(hint.picker_hint()),
                                );
                                entry.insert(
                                    "recovery_hint".to_string(),
                                    Value::Object(h),
                                );
                            }
                        }
                        if let crate::provider::session::ResumeRefusalReason::SessionIdentityMismatch {
                            expected_agent_id,
                            embedded_agent_id,
                            session_id,
                            rollout_path,
                        } = reason
                        {
                            entry.insert(
                                "expected_agent_id".to_string(),
                                json!(expected_agent_id),
                            );
                            entry.insert(
                                "embedded_agent_id".to_string(),
                                json!(embedded_agent_id),
                            );
                            entry.insert(
                                "poisoned_session_id".to_string(),
                                json!(session_id),
                            );
                            if let Some(path) = rollout_path {
                                entry.insert(
                                    "rollout_path".to_string(),
                                    json!(path.to_string_lossy()),
                                );
                            }
                        }
                    }
                    Value::Object(entry)
                })
                .collect();
            let unresumable_ids: Vec<&str> =
                unresumable.iter().map(|w| w.agent_id.as_str()).collect();
            // Layer 2 self-healing (leader follow-up 2026-06-22): when
            // EVERY unresumable worker shares the same structured
            // refusal_reason wire string, refine the top-level `status`
            // from the coarse `refused_resume_atomicity` to a class-
            // specific label and overlay an `error` that names the
            // specific cause + concrete recovery moves. The original
            // `refused_resume_atomicity` status is kept as
            // `status_class` so anything matching on the coarse label
            // still works.
            let distinct_wires: std::collections::BTreeSet<&'static str> = unresumable
                .iter()
                .filter_map(|w| w.refusal_reason.as_ref().map(|r| r.wire()))
                .collect();
            let (status_str, error_str): (String, String) = if distinct_wires.len() == 1
                && distinct_wires.len() == unresumable.len()
            {
                // Every entry had a structured reason and they all
                // agreed. Refine.
                let wire = *distinct_wires.iter().next().unwrap_or(&"");
                match wire {
                    "session_backing_store_missing" => {
                        // Collect a flat list of every checked path so
                        // operators can copy/paste-grep for files that
                        // moved. picker_hint per worker gives the
                        // alternate-recovery one-liner.
                        let mut probed: Vec<String> = Vec::new();
                        let mut picker_lines: Vec<String> = Vec::new();
                        for w in unresumable.iter() {
                            if let Some(
                                crate::provider::session::ResumeRefusalReason::SessionBackingStoreMissing {
                                    checked_paths,
                                    recovery_hint,
                                },
                            ) = w.refusal_reason.as_ref()
                            {
                                for p in checked_paths {
                                    probed.push(p.to_string_lossy().into_owned());
                                }
                                if let Some(h) = recovery_hint {
                                    picker_lines.push(format!(
                                        "  {}: try `{}`",
                                        w.agent_id.as_str(),
                                        h.picker_hint(),
                                    ));
                                }
                            }
                        }
                        probed.sort();
                        probed.dedup();
                        let mut msg = format!(
                            "restart refused: provider session backing store missing for {} worker(s) ({}). \
                             Pass --allow-fresh to start a new session, or restore the backing files listed below.",
                            unresumable.len(),
                            unresumable_ids.join(", "),
                        );
                        if !probed.is_empty() {
                            msg.push_str("\nProbed paths (none contained the expected session):");
                            for p in &probed {
                                msg.push_str("\n  ");
                                msg.push_str(p);
                            }
                        }
                        if !picker_lines.is_empty() {
                            msg.push_str("\nProvider picker recovery hints:");
                            for line in &picker_lines {
                                msg.push_str("\n");
                                msg.push_str(line);
                            }
                        }
                        (
                            "refused_session_backing_missing".to_string(),
                            msg,
                        )
                    }
                    "no_persisted_session_id" => (
                        "refused_no_session_id".to_string(),
                        format!(
                            "restart refused: no persisted session_id for {} worker(s) ({}). Pass --allow-fresh to start fresh.",
                            unresumable.len(),
                            unresumable_ids.join(", "),
                        ),
                    ),
                    "provider_resume_unsupported" => (
                        "refused_provider_resume_unsupported".to_string(),
                        format!(
                            "restart refused: provider does not support resume for {} worker(s) ({}). Pass --allow-fresh to start fresh.",
                            unresumable.len(),
                            unresumable_ids.join(", "),
                        ),
                    ),
                    "session_identity_mismatch" => {
                        let mut lines = Vec::new();
                        for w in unresumable.iter() {
                            if let Some(
                                crate::provider::session::ResumeRefusalReason::SessionIdentityMismatch {
                                    expected_agent_id,
                                    embedded_agent_id,
                                    session_id,
                                    rollout_path,
                                },
                            ) = w.refusal_reason.as_ref()
                            {
                                let path = rollout_path
                                    .as_ref()
                                    .map(|p| p.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "<unknown>".to_string());
                                lines.push(format!(
                                    "  {}: session {} points to transcript identity {} at {} (expected {})",
                                    w.agent_id.as_str(),
                                    session_id,
                                    embedded_agent_id,
                                    path,
                                    expected_agent_id
                                ));
                            }
                        }
                        let mut msg = format!(
                            "restart refused: provider session identity mismatch for {} worker(s) ({}). Pass --allow-fresh to discard the poisoned tuple and start fresh.",
                            unresumable.len(),
                            unresumable_ids.join(", "),
                        );
                        if !lines.is_empty() {
                            msg.push_str("\nMismatched sessions:");
                            for line in &lines {
                                msg.push('\n');
                                msg.push_str(line);
                            }
                        }
                        ("refused_session_identity_mismatch".to_string(), msg)
                    }
                    _ => ("refused_resume_atomicity".to_string(), error.clone()),
                }
            } else {
                // Mixed or unstructured reasons — keep the coarse
                // label, but augment the error so it lists each
                // worker's specific reason.
                let per_worker = unresumable
                    .iter()
                    .map(|w| {
                        let reason = w
                            .refusal_reason
                            .as_ref()
                            .map(|r| r.wire().to_string())
                            .unwrap_or_else(|| w.reason.clone());
                        format!("{} ({})", w.agent_id.as_str(), reason)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    "refused_resume_atomicity".to_string(),
                    format!("{error} Per-worker: {per_worker}."),
                )
            };
            json!({
                "ok": false,
                "status": status_str,
                "status_class": "refused_resume_atomicity",
                "allow_fresh": allow_fresh,
                "error": error_str,
                "next_action": "restore the provider session backing files; with approval for legal fresh fallback, run `team-agent restart --session auto`",
                "unresumable": unresumable_detail,
                "unresumable_ids": unresumable_ids,
                "reminder": crate::cli::QUICK_START_REMINDER,
            })
        }
        crate::lifecycle::RestartReport::RefusedResumeNotReady {
            missing,
            allow_fresh,
            deadline,
            elapsed,
            error,
        } => json!({
            "ok": false,
            "kind": "resume_not_ready",
            "reason": "session_capture_incomplete",
            "status": "resume_not_ready",
            "allow_fresh": allow_fresh,
            "error": error,
            "pending_agents": missing.iter().map(|w| w.as_str()).collect::<Vec<_>>(),
            "missing": missing.iter().map(|w| w.as_str()).collect::<Vec<_>>(),
            "session_convergence": {
                "complete": false,
                "deadline_s": deadline.as_secs_f64(),
                "deadline_ms": deadline.as_millis(),
                "elapsed_ms": elapsed.as_millis(),
                "pending_agent_ids": missing.iter().map(|w| w.as_str()).collect::<Vec<_>>(),
            },
            "next_action": "run `team-agent restart --session preserve` after session capture completes; use `team-agent restart --session auto` only with approval for legal fresh fallback",
            "reminder": crate::cli::QUICK_START_REMINDER,
        }),
        crate::lifecycle::RestartReport::RefusedInvalidFirstSendAt {
            invalid,
            allow_fresh,
            error,
        } => json!({
            "ok": false,
            "status": "refused_invalid_first_send_at",
            "allow_fresh": allow_fresh,
            "error": error,
            "next_action": "inspect the invalid session marker; use `team-agent restart --session auto` only with approval for legal fresh fallback",
            "invalid": invalid.iter().map(|w| w.worker_id.as_str()).collect::<Vec<_>>(),
            "reminder": crate::cli::QUICK_START_REMINDER,
        }),
        crate::lifecycle::RestartReport::RefusedNoRestartableSeat { stopped_agents } => json!({
            "ok": false,
            "status": "refused",
            "reason": "no_restartable_seat",
            "stopped_agents": stopped_agents,
            "next_action": "run `team-agent start` to reopen the team, or `team-agent start <id>` to reopen one stopped seat",
        }),
        crate::lifecycle::RestartReport::RefusedDirtyTopology {
            session_name,
            reason,
            error,
            issue_ids,
        } => {
            let repair_team = team
                .filter(|team| !team.is_empty())
                .unwrap_or(session_name.as_str());
            json!({
                "ok": false,
                "status": "refused_dirty_topology",
                "reason": reason,
                "session_name": session_name,
                "error": error,
                "issues": issue_ids
                    .iter()
                    .map(|id| json!({"id": id}))
                    .collect::<Vec<_>>(),
                "next_actions": dirty_topology_next_actions(
                    &reason,
                    &issue_ids,
                    repair_team,
                ),
                "reminder": crate::cli::QUICK_START_REMINDER,
            })
        }
    }
}
