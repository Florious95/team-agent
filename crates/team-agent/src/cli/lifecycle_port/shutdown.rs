use super::shutdown_run::shutdown_with_transport_and_state;
use super::shutdown_anchor::observed_leader_anchor_pane_ids;
use std::path::Path;
use crate::cli::types::CliError;
use serde_json::{Value, json};

///
/// `runtime.shutdown`(`cmd_shutdown`)。
///
/// 0.5.x Phase 1d Batch 5: the workspace-transport branch now routes
/// through `transport_factory::resolve_read_only_transport` so a
/// conpty team's shutdown reaches the shim rather than a
/// no-op tmux backend. Legacy tmux endpoint literal in state still
/// takes the `shutdown_transport_for_endpoint` tmux channel helper
/// path (intentional — this is the "attached explicit tmux
/// endpoint" branch and stays tmux-typed).
///
/// `shutdown_with_transport_and_state` is generic over `&dyn
/// Transport`, so we hand the boxed factory backend down as
/// `&*box`. Factory refusal falls back to the workspace tmux
/// backend byte-equivalent to today so daemon liveness paths
/// don't crash.
pub fn shutdown(
    workspace: &Path,
    keep_logs: bool,
    team: Option<&str>,
) -> Result<Value, CliError> {
    let run_ws = crate::model::paths::canonical_run_workspace(workspace)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let selected = shutdown_state_for_team(&run_ws, team)?;
    let root = crate::state::projection::team_state_key(&selected);
    let mut members = crate::state::persist::with_runtime_state_lock_without_migrations(
        &run_ws, |snapshot| -> Result<Vec<String>, CliError> {
            let raw = snapshot.unwrap_or(selected.clone());
            let current = if raw["teams"][&root].is_object() {
                crate::state::projection::project_top_level_view(&raw, &root)
            } else { raw.clone() };
            crate::lifecycle::launch::ensure_stop_owner_allowed_for_state(&current, None)
                .map_err(|error| CliError::Runtime(error.to_string()))?;
            super::shutdown_descendants(&raw, &root).map_err(CliError::Runtime)
        },
    )??;
    members.push(root.clone());
    let mut stopped = Vec::new();
    for member in members {
        // Reload after each child commit: a stale snapshot would resurrect its receiver.
        let state = crate::state::persist::with_runtime_state_lock_without_migrations(
            &run_ws, |snapshot| -> Result<Value, CliError> {
                let raw = snapshot.unwrap_or(selected.clone());
                if member != root && !crate::state::owner_gate::team_ancestors(&raw, &member)
                    .map_err(CliError::Runtime)?.contains(&root) {
                    return Err(CliError::Runtime("child team changed parent before shutdown".into()));
                }
                let current = if raw["teams"][&member].is_object() {
                    crate::state::projection::project_top_level_view(&raw, &member)
                } else { raw };
                crate::lifecycle::launch::ensure_stop_owner_allowed_for_state(&current, None)
                    .map_err(|error| CliError::Runtime(error.to_string()))?;
                Ok(current)
            },
        )??;
        let scope = if member == root { team } else { Some(member.as_str()) };
        let mut result = shutdown_selected(&run_ws, keep_logs, scope, state)?;
        if member == root {
            if !stopped.is_empty() { result["stopped_descendants"] = json!(stopped); }
            return Ok(result);
        }
        if result["ok"] != true || result["verification_degraded"] == true {
            return Ok(json!({"ok":false, "status":"dirty_state",
                "reason":"descendant_shutdown_failed", "team":root,
                "descendant":member, "descendant_receipt":result}));
        }
        stopped.push(member);
    }
    unreachable!("family includes its root")
}

pub(crate) fn shutdown_descendants(state: &Value, root: &str) -> Result<Vec<String>, String> {
    crate::state::owner_gate::team_ancestors(state, root)?;
    let mut descendants = Vec::new();
    if let Some(teams) = state["teams"].as_object() {
        for (key, team) in teams {
            if key == root || (team["status"] == "shutdown" && !team["leader_receiver"].is_object()) {
                continue;
            }
            if let Ok(ancestors) = crate::state::owner_gate::team_ancestors(state, key) {
                if let Some(depth) = ancestors.iter().position(|parent| parent == root) {
                    descendants.push((std::cmp::Reverse(depth), key.clone()));
                }
            }
        }
    }
    descendants.sort();
    Ok(descendants.into_iter().map(|(_, key)| key).collect())
}

fn shutdown_selected(
    workspace: &Path, keep_logs: bool, team: Option<&str>, state: Value,
) -> Result<Value, CliError> {
    let run_ws = crate::model::paths::canonical_run_workspace(workspace)
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    if let Some(endpoint) = legacy_worker_tmux_endpoint(&state) {
        let transport = shutdown_transport_for_endpoint(endpoint);
        return shutdown_with_transport_and_state(
            workspace,
            keep_logs,
            team,
            &transport,
            Some(state),
        );
    }
    let boxed: Box<dyn crate::transport::Transport> =
        match crate::transport_factory::resolve_read_only_transport(
            &run_ws,
            Some(&state),
            crate::transport_factory::TransportPurpose::Shutdown,
        ) {
            Ok(r) => r.backend,
            Err(_) => Box::new(shutdown_workspace_transport(&run_ws)),
        };
    shutdown_with_transport_and_state(workspace, keep_logs, team, boxed.as_ref(), Some(state))
}

/// E12 ①:从 state 锚 pane_id(leader_receiver/team_owner,top+teams)映射到其所在 session
/// (经同一帧 list_targets pane→session)。state 无任何锚 → 退命名判据 + spare_fallback event。
pub(super) fn anchor_sessions_from_state(
    state: &Value,
    endpoint: Option<&str>,
    pane_targets: &[crate::transport::PaneInfo],
    event_log: &crate::event_log::EventLog,
) -> std::collections::BTreeSet<String> {
    let anchor_pane_ids = observed_leader_anchor_pane_ids(state, endpoint, pane_targets);
    if anchor_pane_ids.is_empty() {
        // 无锚(state 损坏/未记)→ 退纯命名前缀判据(下游 sessions_to_kill 仍 spare 前缀)。
        let _ = event_log.write(
            "shutdown.spare_fallback_to_naming",
            json!({"reason": "no leader_receiver/team_owner pane anchor in state"}),
        );
        return std::collections::BTreeSet::new();
    }
    pane_targets
        .iter()
        .filter(|pane| anchor_pane_ids.contains(pane.pane_id.as_str()))
        .map(|pane| pane.session.as_str().to_string())
        .collect()
}

pub fn shutdown_with_transport(
    workspace: &Path,
    keep_logs: bool,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<Value, CliError> {
    shutdown_with_transport_and_state(workspace, keep_logs, team, transport, None)
}

pub(super) fn retain_native_shutdown_receipts(result: Result<Value, CliError>, receipts: &[Value]) -> Result<Value, CliError> {
    match result {
        Err(error) if !receipts.is_empty() => Ok(json!({
            "ok":false,"status":"failed","phase":"shutdown","error":error.to_string(),
            "native_receipts":receipts,
        })),
        other => other,
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct ShutdownClosureInput {
    pub(super) killed: bool,
    pub(super) target_named: bool,
    pub(super) listing_known: bool,
    pub(super) listed_gone: bool,
    pub(super) endpoint_matches: bool,
    pub(super) absence_verified: bool,
    pub(super) carriers_gone: bool,
    pub(super) kill_error: bool,
    pub(super) session_residuals: bool,
    pub(super) process_residuals: bool,
    pub(super) file_residuals: bool,
    pub(super) spared: bool,
    pub(super) degraded: bool,
}

pub(super) fn shutdown_closure(input: ShutdownClosureInput) -> (bool, bool) {
    let verified_absence = input.target_named && input.listing_known && input.listed_gone
        && input.endpoint_matches && input.absence_verified && input.carriers_gone && !input.spared;
    let closed = (input.killed || verified_absence) && !input.kill_error
        && !input.session_residuals && !input.process_residuals && !input.file_residuals;
    (closed, closed && !input.spared && !input.degraded)
}

/// T5 (harvest §1 / A2): the bounded stop RETAINS the JoinHandle and reclaims the
/// worker thread — on a timely result it joins immediately; on timeout it gives the
/// thread one short grace join window instead of dropping it detached (repeated
/// shutdowns no longer accumulate leaked threads racing the same workspace).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoordinatorStopObservation {
    NotNeeded,
    Gone,
    Running,
}

pub(crate) struct ShutdownOutcome {
    pub(crate) ok: bool,
    pub(crate) status: &'static str,
    pub(crate) phase: Option<&'static str>,
}

pub(crate) struct ShutdownOutcomeInput {
    pub(crate) kill_error: bool,
    pub(crate) session_residuals: bool,
    pub(crate) process_residuals: bool,
    pub(crate) owned_file_residuals: bool,
    pub(crate) cleanup_truth_degraded: bool,
    pub(crate) coordinator_timeout: bool,
    pub(crate) coordinator_stop_ok: Option<bool>,
    pub(crate) coordinator_post_stop: CoordinatorStopObservation,
    /// unit-2 (Stage 1) false-green guard:
    /// `true` when the workspace had a target worker session name AND
    /// the cleanup did NOT confirm kill of that name (i.e. the target
    /// was spared, leaving the worker alive while ok/status:"ok" would
    /// otherwise be reported — the 0.3.39 shutdown false-green shape).
    ///
    /// Default `false` for callers that have no target (legacy bare
    /// shutdown on a not-yet-bound workspace) so the existing
    /// well-defined OK branch keeps working.
    pub(crate) target_session_spared: bool,
}

pub(crate) fn classify_shutdown_outcome(input: ShutdownOutcomeInput) -> ShutdownOutcome {
    let coordinator_clean = match input.coordinator_post_stop {
        CoordinatorStopObservation::Gone => true,
        CoordinatorStopObservation::Running => false,
        CoordinatorStopObservation::NotNeeded => {
            !input.coordinator_timeout && input.coordinator_stop_ok.unwrap_or(true)
        }
    };
    let ok = coordinator_clean
        && !input.kill_error
        && !input.session_residuals
        && !input.process_residuals
        && !input.owned_file_residuals
        && !input.cleanup_truth_degraded
        // unit-2 false-green guard: refuse OK when the configured worker
        // session was spared (still alive). The user asked for shutdown,
        // not "shutdown but maybe keep the session" — make the disagreement
        // explicit instead of paint-it-green.
        && !input.target_session_spared;
    if ok {
        return ShutdownOutcome {
            ok,
            status: "ok",
            phase: None,
        };
    }
    let (status, phase) = if input.coordinator_timeout && !coordinator_clean {
        ("timeout", Some("stop_coordinator"))
    } else if input.cleanup_truth_degraded {
        ("partial", Some("os_probe"))
    } else if input.kill_error
        || input.session_residuals
        || input.process_residuals
        || input.owned_file_residuals
    {
        ("failed", None)
    } else if input.target_session_spared {
        // The worker session that was supposed to be killed survived
        // because the cleanup decision spared it (dirty topology — e.g.
        // 0.3.39 leader_receiver.session_name == worker session). Surface
        // a status that names the cause instead of fall-through "partial".
        ("dirty_state", Some("target_session_spared"))
    } else {
        ("partial", None)
    };
    ShutdownOutcome { ok, status, phase }
}

pub(super) fn coordinator_post_stop_observation(
    workspace: &crate::coordinator::WorkspacePath,
    pid: Option<crate::coordinator::Pid>,
) -> CoordinatorStopObservation {
    if let Some(pid) = pid {
        match crate::coordinator::pid_is_running(pid) {
            Ok(true) => return CoordinatorStopObservation::Running,
            Ok(false) => return CoordinatorStopObservation::Gone,
            Err(_) => {}
        }
    }
    let health = crate::coordinator::coordinator_health(workspace);
    match health.status {
        crate::coordinator::CoordinatorHealthStatus::Running => {
            CoordinatorStopObservation::Running
        }
        crate::coordinator::CoordinatorHealthStatus::Missing
        | crate::coordinator::CoordinatorHealthStatus::InvalidPid
        | crate::coordinator::CoordinatorHealthStatus::Stale => {
            CoordinatorStopObservation::Gone
        }
    }
}

pub(super) fn stop_coordinator_bounded(
    workspace: crate::coordinator::WorkspacePath,
    timeout: std::time::Duration,
) -> Option<Result<crate::coordinator::types::StopReport, String>> {
    stop_coordinator_bounded_with(workspace, timeout, |workspace| {
        crate::coordinator::stop_coordinator(workspace).map_err(|error| error.to_string())
    })
}

pub(crate) fn stop_coordinator_bounded_with<F>(
    workspace: crate::coordinator::WorkspacePath,
    timeout: std::time::Duration,
    stop: F,
) -> Option<Result<crate::coordinator::types::StopReport, String>>
where
    F: FnOnce(
            &crate::coordinator::WorkspacePath,
        ) -> Result<crate::coordinator::types::StopReport, String>
        + Send
        + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let result = stop(&workspace);
        let _ = tx.send(result);
    });
    let outcome = rx.recv_timeout(timeout).ok();
    if outcome.is_some() {
        // The worker already sent its result; the join is immediate.
        let _ = handle.join();
        return outcome;
    }
    // Timeout: grant a short grace window for the worker to wind down, then join if
    // it finished; a still-stuck stop is reported as timeout either way (the grace
    // join keeps the common slightly-late case from leaking a detached thread).
    match rx.recv_timeout(std::time::Duration::from_millis(250)) {
        Ok(late) => {
            let _ = handle.join();
            Some(late)
        }
        Err(_) => {
            if handle.is_finished() {
                let _ = handle.join();
            }
            None
        }
    }
}

pub(super) struct ShutdownDeadline {
    pub(super) start: std::time::Instant,
    pub(super) timeout: std::time::Duration,
}

impl ShutdownDeadline {
    pub(super) fn new(timeout: std::time::Duration) -> Self {
        Self {
            start: std::time::Instant::now(),
            timeout,
        }
    }

    pub(super) fn check(&self, phase: &'static str) -> Result<(), CliError> {
        if self.start.elapsed() >= self.timeout {
            return Err(CliError::Runtime(
                json!({
                    "ok": false,
                    "status": "timeout",
                    "phase": phase,
                })
                .to_string(),
            ));
        }
        Ok(())
    }

    pub(super) fn remaining(&self) -> std::time::Duration {
        self.timeout.saturating_sub(self.start.elapsed())
    }
}

pub(super) fn shutdown_state_for_team(workspace: &Path, team: Option<&str>) -> Result<Value, CliError> {
    if let Some(team) = team {
        crate::state::projection::select_runtime_state(workspace, Some(team))
            .map_err(CliError::from)
    } else {
        crate::state::persist::load_runtime_state(workspace).map_err(CliError::from)
    }
}

pub(super) fn shutdown_workspace_transport(workspace: &Path) -> crate::tmux_backend::TmuxBackend {
    crate::tmux_backend::TmuxBackend::for_workspace(workspace)
}

fn shutdown_transport_for_endpoint(endpoint: &str) -> crate::tmux_backend::TmuxBackend {
    if Path::new(endpoint).is_absolute() {
        crate::tmux_backend::TmuxBackend::for_tmux_endpoint(endpoint)
    } else {
        crate::tmux_backend::TmuxBackend::for_socket_name(endpoint)
    }
}

pub(super) fn legacy_worker_tmux_endpoint(state: &Value) -> Option<&str> {
    state
        .get("tmux_endpoint")
        .and_then(Value::as_str)
        .or_else(|| state.get("tmux_socket").and_then(Value::as_str))
        .filter(|endpoint| !endpoint.is_empty())
}
