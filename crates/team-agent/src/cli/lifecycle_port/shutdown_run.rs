use super::{CoordinatorStopObservation, ShutdownOutcomeInput, classify_shutdown_outcome};
use super::{
    ShutdownClosureInput, ShutdownDeadline, coordinator_post_stop_observation,
    legacy_worker_tmux_endpoint, retain_native_shutdown_receipts, shutdown_closure,
    shutdown_state_for_team, stop_coordinator_bounded,
};
use super::shutdown_ownership::{
    SessionOwnership, bare_shutdown_socket_cleanup, cleanup_owned_empty_endpoint,
    owned_shutdown_endpoint, push_unique_session, session_ownership, state_for_session,
    state_generation,
};
#[cfg(windows)]
use super::shutdown_residuals::shutdown_conpty_shim;
use super::shutdown_residuals::{
    cleanup_owned_team_windows, extend_protection_with_native_failures, native_failure_panes,
    pane_pids_for_session, reap_workspace_process_residuals, session_residuals_after_reap,
    session_residuals_after_reap_many,
};
use super::shutdown_anchor::{
    collect_session_worker_panes, event_log_write_session_spared,
    extend_protection_with_leader_panes, observed_leader_anchor_pane_ids,
};
use super::shutdown_state::{
    coordinator_stop_reason_for_shutdown, mark_active_team_shutdown, mark_agents_stopped,
    mark_confirmed_worker_stops, mark_matching_session_teams_stopped, promote_live_sibling_after_scoped_shutdown,
    stop_status_wire,
};
use super::errors::tmux_absent_error;
use std::path::Path;
use crate::cli::types::CliError;
use serde_json::{Value, json};
use crate::lifecycle::reaper::{
    ShutdownReapScope, process_residuals, protect_sibling_carriers, protect_unverified_panes,
    reap_process_tree, shutdown_protection_set, shutdown_table_snapshot, state_process_roots,
    value_u32, wait_for_processes_gone,
};

pub(super) fn shutdown_with_transport_and_state(
    workspace: &Path,
    keep_logs: bool,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
    state: Option<Value>,
) -> Result<Value, CliError> {
    crate::os_probe::clear_probe_timeout();
    let deadline = ShutdownDeadline::new(std::time::Duration::from_secs(20));
    let run_workspace = crate::model::paths::canonical_run_workspace(workspace)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let _started_event = crate::event_log::EventLog::new(&run_workspace)
        .write(
            "lifecycle.shutdown.started",
            json!({
                "keep_logs": keep_logs,
                "team": team,
            }),
        )
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let mut state = match state {
        Some(state) => state,
        None => shutdown_state_for_team(&run_workspace, team)?,
    };
    let _followups = crate::station::agenda::Store::stop_submits(&run_workspace,
        &crate::state::projection::team_state_key(&state), None).map_err(CliError::Runtime)?;
    #[cfg(unix)]
    let native_receipts = if crate::contract_runtime::framework::has_contract(&state) {
        crate::contract_runtime::framework::stop_selected_with_budget(&run_workspace, &state,
            deadline.timeout.saturating_sub(deadline.start.elapsed()))
            .map_err(|error| CliError::Runtime(error.to_string()))?
    } else { Vec::new() };
    #[cfg(not(unix))]
    let native_receipts: Vec<Value> = Vec::new();
    let retained_native_receipts = native_receipts.clone();
    let result = (|| -> Result<Value, CliError> {
    let native_failed_rows: Vec<_> = native_receipts.iter()
        .filter(|receipt| receipt["status"] == "failed")
        .filter_map(|receipt| receipt["agent_id"].as_str())
        .filter_map(|id| state.get("agents")?.get(id).map(|row| (id.to_owned(), row.clone())))
        .collect();
    let native_team = crate::state::projection::team_state_key(&state);
    let restore_native_rows = |state: &mut Value| {
        for (id, row) in &native_failed_rows {
            state["agents"][id.as_str()] = row.clone();
            if let Some(team) = state.get_mut("teams").and_then(|teams| teams.get_mut(&native_team)) {
                team["agents"][id.as_str()] = row.clone();
            }
        }
    };
    let native_failed_panes = native_failure_panes(&native_receipts, transport);
    deadline.check("refresh_provider_sessions")?;
    let captured_missing_sessions =
        crate::lifecycle::restart::refresh_missing_provider_sessions(&mut state)
            .map_err(|e| CliError::Runtime(e.to_string()))?;
    let session_name = state
        .get("session_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(crate::transport::SessionName::new);
    // PERF-6 C-①-1: ONE process-table snapshot for the whole happy path; the
    // protected / pgid / kill / wait sets all derive from it (N39 same-source).
    // A probe failure is observable, not a silent empty table (swallow batch 1).
    let unverified_carriers = crate::lifecycle::carrier::protected_roots(&state, team.is_none()).into_values()
        .filter(|observation| observation.state != crate::lifecycle::carrier::CarrierState::Reused)
        .map(|observation| observation.detail).collect::<Vec<_>>();
    let mut probe_degraded = !unverified_carriers.is_empty();
    let entry_table = shutdown_table_snapshot(&run_workspace, &mut probe_degraded, "entry");
    let mut protected = shutdown_protection_set(&entry_table);
    extend_protection_with_leader_panes(&mut protected, transport, &state, &entry_table);
    extend_protection_with_native_failures(&mut protected, &native_receipts, transport, &entry_table);
    let reap_scope = if team.is_some() {
        ShutdownReapScope::ScopedTeam
    } else {
        ShutdownReapScope::Workspace
    };
    deadline.check("process_roots")?;
    let panes = transport.list_targets();
    let owned = session_name.as_ref().zip(panes.as_ref().ok()).is_some_and(|(session, targets)|
        session_ownership(&run_workspace, &state, transport, session, targets) == SessionOwnership::Owned);
    let scoped = matches!(reap_scope, ShutdownReapScope::ScopedTeam);
    if scoped { protect_sibling_carriers(&mut protected, &state, &entry_table); }
    // Whole-session ownership and process-tree ownership are separate:
    // an unregistered shell in an owned session is not a process root.
    let mut process_protection = protected.clone();
    if scoped {
        protect_unverified_panes(&mut process_protection, &state, &entry_table, panes.as_deref().unwrap_or_default(), owned);
    }
    let mut root_pids = state_process_roots(&state, reap_scope)
        .into_iter()
        .filter(|pid| (!scoped || panes.is_ok()) && !process_protection.contains_pid(*pid))
        .collect::<Vec<_>>();
    let pane_pids = session_name
        .as_ref()
        .filter(|_| owned)
        .map(|session| {
            pane_pids_for_session(panes.as_deref().unwrap_or_default(), session)
                .into_iter()
                .filter(|pid| !process_protection.contains_pid(*pid))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    root_pids.extend(pane_pids);
    root_pids.sort_unstable();
    root_pids.dedup();
    #[cfg(unix)]
    if let Some(mut partial) = drain_rpc_workers(
        &run_workspace, &mut state, transport, &deadline, |row, pid| {
            owned && root_pids.contains(&pid) && !process_protection.contains_pid(pid)
                && panes.as_deref().unwrap_or_default().iter().any(|p| {
                    p.pane_pid == Some(pid) && row["pane_id"] == p.pane_id.as_str()
                        && Some(&p.session) == session_name.as_ref()
                })
        },
    )? {
        partial["native_receipts"] = json!(native_receipts);
        return Ok(partial);
    }
    deadline.check("reap_process_tree")?;
    let process_event_log = crate::event_log::EventLog::new(&run_workspace);
    reap_process_tree(
        &run_workspace,
        &state,
        &root_pids,
        &process_protection,
        &entry_table,
        &process_event_log,
    );

    let mut kill_error = (!native_failed_rows.is_empty())
        .then(|| "native seats not stopped; see native_receipts".to_string())
        .or_else(|| (!unverified_carriers.is_empty())
            .then(|| format!("unverified carrier identity: {}", unverified_carriers.join("; "))));
    let mut killed_sessions = Vec::new();
    let mut killed_worker_panes = std::collections::BTreeSet::new();
    let mut spared_sessions = Vec::new();
    let mut leader_only_spare = false;
    let mut target_listing_known = false;
    let mut listed_target_gone = false;
    let worker_endpoint_matches = transport.tmux_endpoint().as_deref()
        .zip(legacy_worker_tmux_endpoint(&state))
        .is_some_and(|(observed, recorded)| observed == recorded);
    deadline.check("kill_session")?;
    if let Some(session) = session_name.as_ref() {
        // E49: protect every leader's anchor, including a child leader in a
        // parent worker pane. Topology never bypasses the ownership gate.
        let (live_targets_now, live_targets_known) = match transport.list_targets() {
            Ok(targets) => (targets, true),
            Err(error) => {
                push_unique_session(&mut spared_sessions, session.clone());
                kill_error
                    .get_or_insert_with(|| format!("session ownership probe failed: {error}"));
                (Vec::new(), false)
            }
        };
        let leader_anchor_ids = observed_leader_anchor_pane_ids(
            &state, transport.tmux_endpoint().as_deref(), &live_targets_now);
        let ownership = if live_targets_known {
            session_ownership(
                &run_workspace,
                &state,
                transport,
                session,
                &live_targets_now,
            )
        } else {
            SessionOwnership::Unknown
        };
        target_listing_known = live_targets_known;
        listed_target_gone = ownership == SessionOwnership::Gone;
        if ownership != SessionOwnership::Owned {
            push_unique_session(&mut spared_sessions, session.clone());
            if ownership == SessionOwnership::Unknown {
                kill_error.get_or_insert_with(|| {
                    "session ownership is unknown; destructive cleanup refused".to_string()
                });
            }
        } else {
            let session_has_leader_anchor = live_targets_now.iter().any(|target| {
                target.session.as_str() == session.as_str()
                    && leader_anchor_ids.contains(target.pane_id.as_str())
            });
            let session_has_native_failure = live_targets_now.iter().any(|target|
                target.session == *session && native_failed_panes.contains(target.pane_id.as_str()));
            let protected_carrier_panes: std::collections::BTreeSet<String> = live_targets_now.iter()
                .filter(|target| target.pane_pid.is_some_and(|pid| protected.contains_pid(pid)))
                .map(|target| target.pane_id.as_str().to_owned()).collect();
            let session_has_protected_carrier = live_targets_now.iter().any(|target|
                target.session == *session && protected_carrier_panes.contains(target.pane_id.as_str()));
            let protected_panes = leader_anchor_ids.union(&native_failed_panes)
                .chain(protected_carrier_panes.iter()).cloned().collect();
            let managed_anchor = crate::state::projection::state_is_managed_leader(&state)
                && session_has_leader_anchor;
            if managed_anchor || session_has_native_failure || session_has_protected_carrier
            {
                let _ =
                    event_log_write_session_spared(&run_workspace, session, &leader_anchor_ids);
                push_unique_session(&mut spared_sessions, session.clone());
                let worker_panes = collect_session_worker_panes(
                    &state,
                    session.as_str(),
                    &protected_panes,
                    &live_targets_now,
                );
                let event_log = crate::event_log::EventLog::new(&run_workspace);
                let identity_state =
                    state_for_session(&state, session.as_str()).unwrap_or(&state);
                let mut closed_panes = std::collections::BTreeSet::new();
                for pane in &worker_panes {
                    let pane_target = vec![pane.as_str().to_string()];
                    let audit = crate::kill_audit::pre_kill_audit_scoped(
                        &event_log,
                        transport,
                        "shutdown.managed_worker_pane",
                        "kill-pane",
                        &pane_target,
                        &run_workspace,
                        identity_state.get("team_key").and_then(Value::as_str),
                        state_generation(identity_state),
                        "session_marker+state_worker_pane+pane_path",
                        "positive workspace/team ownership",
                    );
                    if let Err(error) = audit {
                        kill_error
                            .get_or_insert_with(|| format!("pre-kill audit failed: {error}"));
                        continue;
                    }
                    match transport.kill_pane(pane) {
                        Ok(()) => {
                            closed_panes.insert(pane.as_str().to_owned());
                            if let Some(pid) = live_targets_now.iter().find(|p| p.pane_id == *pane).and_then(|p| p.pane_pid) {
                                killed_worker_panes.insert((pane.as_str().to_owned(), pid));
                            }
                        }
                        Err(error) if !tmux_absent_error(&error.to_string()) => { kill_error.get_or_insert_with(|| error.to_string()); },
                        Err(_) => (),
                    }
                }
                cleanup_owned_team_windows(&run_workspace, transport, &state, session, &protected_panes);
                leader_only_spare = managed_anchor && !session_has_native_failure
                    && super::shutdown_state::only_own_leader_spared(
                        &state, transport, session, &protected_panes, &live_targets_now, &closed_panes,
                    );
            } else {
                let targets = vec![session.as_str().to_string()];
                let event_log = crate::event_log::EventLog::new(&run_workspace);
                if let Err(error) = crate::kill_audit::pre_kill_audit_scoped(
                    &event_log,
                    transport,
                    "shutdown.team_session",
                    crate::kill_audit::KILL_SESSION,
                    &targets,
                    &run_workspace,
                    state_for_session(&state, session.as_str())
                        .and_then(|identity| identity.get("team_key").and_then(Value::as_str)),
                    state_for_session(&state, session.as_str()).and_then(state_generation),
                    "session_marker+state_session+pane_path",
                    "positive workspace/team ownership",
                ) {
                    kill_error = Some(format!("pre-kill audit failed: {error}"));
                } else if let Err(error) = transport.kill_session(session) {
                    if tmux_absent_error(&error.to_string()) {
                        push_unique_session(&mut killed_sessions, session.clone());
                    } else {
                        kill_error = Some(error.to_string());
                    }
                } else {
                    push_unique_session(&mut killed_sessions, session.clone());
                    killed_worker_panes.extend(live_targets_now.iter().filter(|p| p.session == *session)
                        .filter_map(|p| Some((p.pane_id.as_str().to_owned(), p.pane_pid?))));
                }
                cleanup_owned_team_windows(&run_workspace, transport, &state, session, &protected_panes);
            }
        }
    }
    deadline.check("reap_workspace_residuals")?;
    reap_workspace_process_residuals(
        &run_workspace,
        &state,
        &root_pids,
        transport,
        reap_scope,
        &mut probe_degraded,
        &native_receipts,
        &process_protection,
    );
    if team.is_none() {
        deadline.check("shared_socket_cleanup")?;
        let event_log = crate::event_log::EventLog::new(&run_workspace);
        let cleanup =
            bare_shutdown_socket_cleanup(&run_workspace, transport, &state, &event_log, &native_failed_panes);
        for session in cleanup.killed_sessions {
            push_unique_session(&mut killed_sessions, session);
        }
        spared_sessions = cleanup.spared_sessions;
        if let Some(error) = cleanup.error {
            kill_error.get_or_insert(error);
        }
    }
    spared_sessions.retain(|session| transport.has_session(session).unwrap_or(true));
    deadline.check("session_residuals")?;
    let (mut session_residuals, session_residual_error) = session_residuals_after_reap_many(
        transport,
        &run_workspace,
        &killed_sessions,
        !captured_missing_sessions,
    );
    if let Some(error) = session_residual_error {
        kill_error.get_or_insert(error);
    }
    let mut absence_verified = false;
    if killed_sessions.is_empty() && target_listing_known && listed_target_gone && worker_endpoint_matches {
        if let Some(session) = session_name.as_ref() {
            // A successful empty listing is not enough: verify every existing
            // endpoint boundary, including the primary transport itself.
            let (residuals, error) = session_residuals_after_reap(
                transport, &run_workspace, session, true,
            );
            absence_verified = residuals.is_empty() && error.is_none();
            session_residuals.extend(residuals);
            if let Some(error) = error { kill_error.get_or_insert(error); }
        }
    }
    let event_log = crate::event_log::EventLog::new(&run_workspace);
    let owned_endpoint = owned_shutdown_endpoint(&run_workspace, &state, transport);
    let owned_cleanup = owned_endpoint
        .as_ref()
        .map(|endpoint| cleanup_owned_empty_endpoint(transport, endpoint, &event_log))
        .unwrap_or_default();
    if let Some(error) = owned_cleanup.error.as_ref() {
        kill_error.get_or_insert_with(|| error.clone());
    }
    let owned_file_residuals = owned_cleanup
        .residual_files
        .iter()
        .map(|path| json!({ "path": path }))
        .collect::<Vec<_>>();
    deadline.check("process_residuals")?;
    // Let already-protected-filtered shutdown roots converge before the final
    // snapshot, so a transient OS reaping window is not reported as a residue.
    wait_for_processes_gone(
        &root_pids,
        std::time::Duration::from_millis(500).min(deadline.remaining()),
    );
    deadline.check("process_residuals")?;
    // C-①: the post-verify gets ONE fresh verification snapshot (reaps changed
    // the world; #248 post-verify facts must be current, not the entry view).
    let verify_table =
        shutdown_table_snapshot(&run_workspace, &mut probe_degraded, "post_verify");
    let process_residuals = process_residuals(
        &run_workspace,
        team,
        &root_pids,
        &process_protection,
        &verify_table,
    );
    deadline.check("stop_coordinator")?;
    let mut coordinator_timeout = false;
    let mut coordinator_post_stop = CoordinatorStopObservation::NotNeeded;
    let mut coordinator_pid_for_report = None;
    let coordinator_stop_reason =
        coordinator_stop_reason_for_shutdown(&run_workspace, team, &state)?;
    let should_stop_coordinator = matches!(
        coordinator_stop_reason,
        "bare_shutdown" | "scoped_last_live_team"
    );
    let stopped = if should_stop_coordinator {
        let wp = crate::coordinator::WorkspacePath::new(run_workspace.clone());
        let coordinator_pid_before_stop = crate::coordinator::coordinator_health(&wp).pid;
        coordinator_pid_for_report = coordinator_pid_before_stop.map(|pid| pid.get());
        // Owned termination can use 5s graceful + 5s escalation waits.
        // Await its result within the existing shutdown deadline, not an
        // unrelated 900ms cap that abandons a still-finishing stop worker.
        match stop_coordinator_bounded(wp, deadline.remaining()) {
            Some(Ok(report)) => Some(report),
            Some(Err(error)) => {
                kill_error.get_or_insert(error);
                None
            }
            None => {
                coordinator_timeout = true;
                let wp = crate::coordinator::WorkspacePath::new(run_workspace.clone());
                coordinator_post_stop =
                    coordinator_post_stop_observation(&wp, coordinator_pid_before_stop);
                None
            }
        }
    } else {
        None
    };
    if let Some(stopped) = stopped.as_ref().filter(|stopped| !stopped.ok) {
        let wp = crate::coordinator::WorkspacePath::new(run_workspace.clone());
        coordinator_post_stop = coordinator_post_stop_observation(&wp, stopped.pid);
    }
    let carriers_gone = absence_verified && std::iter::once(&state)
        .chain(state.get("teams").and_then(Value::as_object).into_iter()
            .flat_map(|teams| teams.values()).filter(|_| reap_scope == ShutdownReapScope::Workspace))
        .flat_map(|scope| scope.get("agents").and_then(Value::as_object)
            .into_iter().flat_map(|agents| agents.values()))
        .all(|row| ["provider_pid", "process_id", "pid", "child_pid", "pane_pid"].iter()
            .filter_map(|key| row.get(key).filter(|value| !value.is_null()))
            .all(|value| value_u32(value).is_some_and(|pid|
                crate::lifecycle::carrier::observe(row, pid).state.gone())));
    let probe_timeout = crate::os_probe::probe_timeout();
    let probe_timeout_kind = probe_timeout.as_ref().map(|timeout| timeout.probe);
    // swallow batch 1: a failed ps probe degrades cleanup truthfully — the
    // empty table must never read as a clean "no residual processes". A slow
    // per-process cwd probe is diagnostic only once session/process residuals
    // are otherwise clean.
    let cleanup_truth_degraded = probe_degraded || probe_timeout_kind == Some("ps_table");
    let diagnostic_probe_degraded = probe_timeout_kind == Some("lsof_cwd");
    let other_probe_timeout_degraded =
        probe_timeout.is_some() && !cleanup_truth_degraded && !diagnostic_probe_degraded;
    let verification_degraded =
        cleanup_truth_degraded || diagnostic_probe_degraded || other_probe_timeout_degraded;
    let session_killed = !killed_sessions.is_empty()
        && kill_error.is_none()
        && session_residuals.is_empty()
        && process_residuals.is_empty()
        && owned_file_residuals.is_empty();
    // 0.5.26 (`.team/artifacts/stale-team-saveconflict-locate.md` §7.2):
    // shutdown 只把 agent.status 打成 "stopped" 会让 team 自身留在
    // `status:null` 的"看起来还活着"形态,进而卡活队写入的 SaveConflict。
    // Mark the team shutdown only after verified closure (kill or strict
    // absence), without errors, residuals, spared targets or degradation.
    // Unverified cleanup must retain the dirty state for diagnosis.
    let target_session_spared = session_name.as_ref().is_some_and(|target|
        spared_sessions.iter().any(|session| session == target));
    let (session_closed, clean_stop) = shutdown_closure(ShutdownClosureInput {
        killed: !killed_sessions.is_empty(),
        target_named: session_name.is_some(),
        listing_known: target_listing_known,
        listed_gone: listed_target_gone,
        endpoint_matches: worker_endpoint_matches,
        absence_verified,
        carriers_gone,
        kill_error: kill_error.is_some(),
        session_residuals: !session_residuals.is_empty(),
        process_residuals: !process_residuals.is_empty(),
        file_residuals: !owned_file_residuals.is_empty(),
        spared: target_session_spared,
        degraded: verification_degraded,
    });
    let managed_spare = target_session_spared && leader_only_spare && spared_sessions.len() == 1;
    let mut outcome = classify_shutdown_outcome(ShutdownOutcomeInput {
        kill_error: kill_error.is_some(),
        session_residuals: !session_residuals.is_empty(),
        process_residuals: !process_residuals.is_empty(),
        owned_file_residuals: !owned_file_residuals.is_empty(),
        cleanup_truth_degraded,
        coordinator_timeout,
        coordinator_stop_ok: stopped.as_ref().map(|stopped| stopped.ok),
        coordinator_post_stop,
        target_session_spared: target_session_spared && !managed_spare,
    });
    if outcome.ok && managed_spare {
        outcome.status = "stopped";
        outcome.phase = Some("leader_session_spared");
    }
    let clean_stop = clean_stop || (outcome.status == "stopped" && !verification_degraded);
    // An unclean spare must retain its live seat registrations.
    let mut partial_worker_stops = Vec::new();
    let mut scoped_stops = Vec::new();
    if clean_stop {
        if team.is_some() {
            scoped_stops.extend(state["agents"].as_object().into_iter().flatten()
                .filter(|(_, row)| row["status"] == "running").map(|(id, _)| id.clone()));
        }
        let rpc_ids: Vec<_> = state["agents"].as_object().into_iter().flatten()
            .filter(|(_, row)| row["pi_rpc"].is_object() && row["status"] == "running")
            .map(|(id, _)| id.clone()).collect();
        mark_agents_stopped(&mut state);
        if !rpc_ids.is_empty() {
            publish_stops(&run_workspace, &mut state, &rpc_ids)?;
        }
    } else if let Some(stops) = mark_confirmed_worker_stops(&mut state, &native_receipts, &killed_worker_panes) {
        partial_worker_stops = stops;
        publish_stops(&run_workspace, &mut state, &partial_worker_stops)?;
    }
    restore_native_rows(&mut state);
    let team_shutdown_status = "shutdown";
    deadline.check("save_state")?;
    if team.is_some() {
        if clean_stop {
            mark_active_team_shutdown(&mut state, team_shutdown_status);
        }
        let intent = crate::state::repository::StateWriteIntent::ShutdownTeam { team_key: team, clean: clean_stop };
        match crate::state::repository::StateRepository::new(&run_workspace).save(intent, &state) {
            // Report confirmed stops without retrying release against a new receiver.
            Err(error @ crate::state::StateError::SaveConflict(_)) if !scoped_stops.is_empty() => {
                partial_worker_stops = scoped_stops;
                outcome.ok = false;
                outcome.status = "partial";
                outcome.phase = Some("save_state");
                kill_error = Some(error.to_string());
            }
            Err(error) => return Err(error.into()),
            Ok(()) if clean_stop => promote_live_sibling_after_scoped_shutdown(&run_workspace, &state)?,
            Ok(()) => {}
        }
    } else {
        if clean_stop {
            mark_matching_session_teams_stopped(
                &mut state, session_name.as_ref(), true, team_shutdown_status,
            );
        }
        restore_native_rows(&mut state);
        crate::state::repository::StateRepository::new(&run_workspace).save(
            crate::state::repository::StateWriteIntent::ShutdownTeam {
                team_key: None,
                clean: clean_stop,
            },
            &state,
        )?;
    }
    let coordinator_status = if coordinator_timeout {
        "timeout"
    } else {
        stopped
            .as_ref()
            .map(|stopped| stop_status_wire(stopped.status))
            .unwrap_or("not_stopped")
    };
    let coordinator_pid = stopped
        .as_ref()
        .and_then(|stopped| stopped.pid.map(|p| p.get()));
    let coordinator_pid = coordinator_pid.or(coordinator_pid_for_report);
    let ok = outcome.ok;
    let status = outcome.status;
    let phase = outcome.phase;
    let probe_timeout_value = probe_timeout.as_ref().map(|timeout| {
        json!({
            "probe": timeout.probe,
            "pid": timeout.pid,
            "timeout_ms": timeout.timeout_ms,
        })
    });
    let _event = crate::event_log::EventLog::new(&run_workspace)
        .write(
            "lifecycle.shutdown",
            json!({
                "keep_logs": keep_logs,
                "team": team,
                "session_name": session_name.as_ref().map(|s| s.as_str().to_string()),
                "session_killed": session_killed,
                "session_closed": session_closed,
                "killed_sessions": killed_sessions.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                "spared_sessions": spared_sessions.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                "coordinator_status": coordinator_status,
                "coordinator_stop_reason": coordinator_stop_reason,
                "status": status,
                "phase": phase,
                "verification_degraded": verification_degraded,
                "probe_timeout_kind": probe_timeout_kind,
                "probe_timeout": probe_timeout_value,
                "owned_endpoint": owned_endpoint.as_ref().map(|endpoint| endpoint.endpoint.clone()),
                "owned_files_removed": owned_cleanup.removed_files.clone(),
                "owned_files_skipped": owned_cleanup.skipped_files.clone(),
                "owned_file_residuals": owned_file_residuals.clone(),
            }),
        )
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    // 0.5.x Windows portability Batch 6 Option A (leader
    // constraint 3): if a ConPTY shim was recorded in
    // `state.transport.shim.pid`, terminate it explicitly via
    // `platform::process::terminate_pid`.
    //
    // Batch 7 refinement: the field is emitted into the shutdown
    // JSON only on Windows so Unix golden fixtures stay
    // byte-preserving. The Unix behavior is a no-op (no shim
    // concept there); adding a placeholder key would just noise
    // up the fixtures.
    let mut response = json!({
        "ok": ok,
        "status": status,
        "phase": phase,
        "verification_degraded": verification_degraded,
        "probe_degraded": probe_degraded,
        "probe_timeout_kind": probe_timeout_kind,
        "probe_timeout": probe_timeout_value,
        "keep_logs": keep_logs,
        "team": team,
        "session_name": session_name.map(|s| s.as_str().to_string()),
        "session_killed": session_killed,
        "session_closed": session_closed,
        "killed_sessions": killed_sessions.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        "spared_sessions": spared_sessions.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        "residuals": {
            "sessions": session_residuals,
            "processes": process_residuals,
            "owned_files": owned_file_residuals,
        },
        "error": kill_error,
        "coordinator_stop_reason": coordinator_stop_reason,
        "coordinator": {
            "status": coordinator_status,
            "pid": coordinator_pid,
            "stop_reason": coordinator_stop_reason,
        },
    });
    if !partial_worker_stops.is_empty() {
        response["effects"] = json!({ "worker_seats_stopped": partial_worker_stops });
    }
    if !native_receipts.is_empty() {
        response["native_receipts"] = json!(native_receipts);
    }
    #[cfg(windows)]
    {
        if let Some(obj) = response.as_object_mut() {
            obj.insert(
                "conpty_shim".to_string(),
                shutdown_conpty_shim(&run_workspace),
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = &run_workspace;
    }
    // E7 unregister-after-success (host-leader-registry-design §14 step 6):
    // Only prune the derived registry entry when the canonical shutdown
    // succeeded and there was no dirty_state / verification degradation.
    // Failed/degraded shutdowns leave the entry STALE so operators can
    // decide.
    if ok && !verification_degraded && !probe_degraded {
        let _ =
            crate::cli::leader_port::unregister_after_shutdown_success(&run_workspace, team);
    }
    Ok(response)
    })();
    retain_native_shutdown_receipts(result, &retained_native_receipts)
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

#[cfg(unix)]
fn drain_rpc_workers(
    workspace: &Path,
    state: &mut Value,
    transport: &dyn crate::transport::Transport,
    deadline: &ShutdownDeadline,
    authorized: impl Fn(&Value, u32) -> bool,
) -> Result<Option<Value>, CliError> {
    use crate::lifecycle::{carrier, launch::rpc_worker};
    let team = crate::state::projection::team_state_key(state);
    let mut failures = Vec::new();
    let mut drained = Vec::new();
    for (id, row) in state["agents"].as_object_mut().into_iter().flatten() {
        if row["status"] != "running" || !crate::pi_rpc::selected(row) {
            continue;
        }
        deadline.check("pi_rpc_drain")?;
        let Some(pid) = carrier::pane_pid(row) else {
            failures.push(format!("{id}: missing carrier"));
            continue;
        };
        if carrier::observe(row, pid).state.gone() {
            continue;
        }
        if !authorized(row, pid) {
            failures.push(format!("{id}: protected or unverified carrier"));
            continue;
        }
        match rpc_worker::drain(workspace, &team, id, row, transport, true) {
            Ok(()) => drained.push(id.clone()),
            Err(error) => failures.push(format!("{id}: {error}")),
        }
    }
    Ok((!failures.is_empty()).then(|| {
        json!({
            "ok":false, "status":"partial", "phase":"pi_rpc_drain",
            "error":failures.join("; "), "verification_degraded":true,
            "effects":{"pi_rpc_drained":drained},
        })
    }))
}
