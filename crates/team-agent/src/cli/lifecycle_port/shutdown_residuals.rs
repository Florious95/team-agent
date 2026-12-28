use super::shutdown_workspace_transport;
use super::shutdown_ownership::{SessionOwnership, session_ownership, state_generation};
use super::collect_state_leader_anchor_pane_ids;
use super::shutdown_anchor::extend_protection_with_leader_panes;
use super::errors::tmux_absent_error;
use std::path::Path;
use serde_json::{json, Value};
use crate::lifecycle::reaper::{ShutdownProtection, ShutdownReapScope, extend_protection_with_process_root, matched_processes, protect_unverified_panes, reap_process_tree, shutdown_protection_set, shutdown_table_snapshot};
use crate::platform::process_table::ProcessRow as ProcessInfo;

#[cfg(unix)]
pub(super) fn drain_rpc_workers(
    workspace: &Path,
    state: &mut Value,
    transport: &dyn crate::transport::Transport,
    deadline: &super::ShutdownDeadline,
    authorized: impl Fn(&Value, u32) -> bool,
) -> Result<Option<Value>, crate::cli::types::CliError> {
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

pub(super) fn native_failure_panes(
    receipts: &[Value],
    transport: &dyn crate::transport::Transport,
) -> std::collections::BTreeSet<String> {
    let normalize = |endpoint: &str| {
        let backend = crate::tmux_backend::TmuxBackend::for_tmux_endpoint(endpoint);
        let resolved = crate::transport::Transport::tmux_endpoint(&backend).unwrap_or_else(|| endpoint.to_string());
        Path::new(&resolved).canonicalize().map(|path| path.to_string_lossy().into_owned()).unwrap_or(resolved)
    };
    let endpoint = transport.tmux_endpoint().map(|endpoint| normalize(&endpoint));
    receipts.iter().filter(|receipt| receipt["status"] == "failed")
        .filter(|receipt| endpoint.is_some() && receipt["endpoint"].as_str().map(normalize) == endpoint)
        .filter_map(|receipt| receipt["pane_id"].as_str().map(str::to_owned)).collect()
}

pub(super) fn extend_protection_with_native_failures(
    protected: &mut ShutdownProtection,
    receipts: &[Value],
    transport: &dyn crate::transport::Transport,
    table: &[ProcessInfo],
) {
    let panes = native_failure_panes(receipts, transport);
    let mut roots: Vec<u32> = receipts.iter().filter(|receipt| receipt["status"] == "failed")
        .filter_map(|receipt| receipt["process_pid"].as_u64().and_then(|pid| u32::try_from(pid).ok())).collect();
    if !panes.is_empty() {
        roots.extend(transport.list_targets().unwrap_or_default().iter()
            .filter(|pane| panes.contains(pane.pane_id.as_str())).filter_map(|pane| pane.pane_pid));
    }
    for root in roots {
        extend_protection_with_process_root(protected, root, table);
    }
}

/// Remove legacy adaptive display windows without reopening a display backend.
/// Every target is scoped to the selected transport and passes the same
/// ownership/protection audit as the rest of shutdown. Unknown or protected
/// targets are intentionally left in place.
pub(super) fn cleanup_owned_team_windows(
    workspace: &Path,
    transport: &dyn crate::transport::Transport,
    state: &Value,
    session: &crate::transport::SessionName,
    native_failed_panes: &std::collections::BTreeSet<String>,
) {
    let Some(agents) = state.get("agents").and_then(Value::as_object) else {
        return;
    };
    let leader_session = state
        .get("leader_receiver")
        .and_then(|receiver| receiver.get("session_name"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| session.as_str());
    let leader_panes =
        collect_state_leader_anchor_pane_ids(state, transport.tmux_endpoint().as_deref());
    let event_log = crate::event_log::EventLog::new(workspace);
    let team_key = state.get("team_key").and_then(Value::as_str);
    let generation = state_generation(state);
    let overview_prefix = format!("team-agent:{}:overview", session.as_str());
    let mut windows = std::collections::BTreeSet::new();
    let mut panes = std::collections::BTreeSet::new();
    for (_agent_id, agent) in agents {
        let Some(display) = agent.get("display").and_then(Value::as_object) else {
            continue;
        };
        if display.get("backend").and_then(Value::as_str) != Some("adaptive") {
            continue;
        }
        if display.get("status").and_then(Value::as_str) == Some("stopped") {
            continue;
        }
        if let Some(window) = display
            .get("workspace_window")
            .or_else(|| display.get("window"))
            .or_else(|| agent.get("window"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            if window == overview_prefix || window.starts_with(&format!("{overview_prefix}-")) {
                windows.insert(format!("{leader_session}:{window}"));
            }
        }
        if let Some(pane) = display.get("pane_id").and_then(Value::as_str) {
            if pane.starts_with('%') && !leader_panes.contains(pane) {
                panes.insert(pane.to_string());
            }
        }
    }
    if let Ok(live_windows) = transport.list_windows(&crate::transport::SessionName::new(
        leader_session.to_string(),
    )) {
        for window in live_windows {
            let name = window.as_str();
            if name == overview_prefix || name.starts_with(&format!("{overview_prefix}-")) {
                windows.insert(format!("{leader_session}:{name}"));
            }
        }
    }
    let live_targets = transport.list_targets().unwrap_or_default();
    for target in &live_targets {
        if leader_panes.contains(target.pane_id.as_str()) {
            continue;
        }
        if let Some(window) = target.window_name.as_ref() {
            if windows.contains(&format!("{}:{}", target.session.as_str(), window.as_str())) {
                panes.remove(target.pane_id.as_str());
            }
        }
    }
    panes.retain(|pane| !native_failed_panes.contains(pane));
    windows.retain(|window| !live_targets.iter().any(|target|
        native_failed_panes.contains(target.pane_id.as_str()) && target.window_name.as_ref()
            .is_some_and(|name| *window == format!("{}:{}", target.session.as_str(), name.as_str()))));
    for target in windows {
        let Some((target_session, target_window)) = target.split_once(':') else {
            continue;
        };
        let Ok(target) = transport.resolve_window_target(
            &crate::transport::SessionName::new(target_session),
            &crate::transport::WindowName::new(target_window),
        ) else { continue };
        let target_text = target.to_string();
        let audit = crate::kill_audit::pre_kill_audit_scoped(
            &event_log,
            transport,
            "shutdown.legacy_display_window",
            "kill-window",
            std::slice::from_ref(&target_text),
            workspace,
            team_key,
            generation,
            "session_marker+state_display_window+team_tag",
            "positive workspace/team ownership",
        );
        if audit.is_ok() {
            let _ = transport.kill_window(&target);
        }
    }
    for pane in panes {
        let audit = crate::kill_audit::pre_kill_audit_scoped(
            &event_log,
            transport,
            "shutdown.legacy_display_pane",
            "kill-pane",
            std::slice::from_ref(&pane),
            workspace,
            team_key,
            generation,
            "state_display_pane+team_session",
            "positive workspace/team ownership",
        );
        if audit.is_ok() {
            let _ = transport.kill_pane(&crate::transport::PaneId::new(pane));
        }
    }
}

/// 0.5.x Windows portability Batch 6 Option A: locate and
/// terminate the ConPTY shim if `state.transport.shim.pid` is
/// recorded. Returns a JSON blob for the shutdown response so
/// operators can distinguish "no shim was ever launched" from
/// "shim terminated cleanly" from "shim already gone".
///
/// Windows-only; caller (`shutdown_with_transport_and_state`)
/// only invokes on Windows. Unix has no shim concept.
#[cfg(windows)]
pub(super) fn shutdown_conpty_shim(workspace: &Path) -> serde_json::Value {
    let Some(pid) = crate::coordinator::conpty_shim::recorded_shim_pid(workspace) else {
        return json!({ "action": "no_shim_recorded" });
    };
    // Prefer graceful termination — Windows maps this to
    // `TerminationOutcome::ForceOnly` (Batch 3 anchor: no
    // SIGTERM equivalent for non-console child), which
    // surfaces the honest audit signal in the JSON.
    let outcome = crate::platform::process::terminate_pid(
        pid,
        crate::platform::process::SignalKind::TerminateForce,
    );
    match outcome {
        Ok(crate::platform::process::TerminationOutcome::Requested) => {
            json!({ "pid": pid, "action": "terminated" })
        }
        Ok(crate::platform::process::TerminationOutcome::AlreadyGone) => {
            json!({ "pid": pid, "action": "already_gone" })
        }
        Ok(crate::platform::process::TerminationOutcome::ForceOnly { reason }) => {
            json!({ "pid": pid, "action": "terminated_force_only", "reason": reason })
        }
        Err(e) => {
            json!({ "pid": pid, "action": "terminate_failed", "reason": e.to_string() })
        }
    }
}

pub(super) fn pane_pids_for_session(
    panes: &[crate::transport::PaneInfo],
    session: &crate::transport::SessionName,
) -> Vec<u32> {
    panes.iter()
        .filter(|pane| pane.session.as_str() == session.as_str())
        .filter_map(|pane| pane.pane_pid)
        .collect()
}

pub(super) fn session_residuals_after_reap(
    transport: &dyn crate::transport::Transport,
    workspace: &Path,
    session: &crate::transport::SessionName,
    check_primary_transport: bool,
) -> (Vec<String>, Option<String>) {
    let mut residual = false;
    let mut error = None;
    if check_primary_transport {
        match transport.has_session(session) {
            Ok(true) => residual = true,
            Ok(false) => {}
            Err(err) if tmux_absent_error(&err.to_string()) => {}
            Err(err) => {
                error = Some(err.to_string());
                residual = true;
            }
        }
    }
    // 0.5.x Phase 1d Batch 5 (design §Batch 5 point 4): a ConPTY
    // team's residual check MUST NOT read the workspace tmux socket
    // + shared default tmux socket as evidence for/against ConPTY
    // residual. Those probes are meaningless for a shim-owned pane
    // universe: they will always return `has_session=false` (no
    // tmux session exists) which would look like "no residual" but
    // gives zero honest information about whether the shim / child
    // panes have actually been reaped. Skip the tmux fallback
    // probes when the primary transport is ConPTY; the primary
    // transport check above already covered the honest question
    // ("does the shim still have this session?").
    let primary_is_conpty = matches!(transport.kind(), crate::transport::BackendKind::ConPty);
    if !primary_is_conpty {
        let workspace_transport = shutdown_workspace_transport(workspace);
        match crate::transport::Transport::has_session(&workspace_transport, session) {
            Ok(true) => residual = true,
            Ok(false) => {}
            Err(err) if tmux_absent_error(&err.to_string()) => {}
            Err(err) => {
                error.get_or_insert_with(|| err.to_string());
                residual = true;
            }
        }
        let default_transport = crate::tmux_backend::TmuxBackend::new();
        match crate::transport::Transport::has_session(&default_transport, session) {
            Ok(true) => residual = true,
            Ok(false) => {}
            Err(err) if tmux_absent_error(&err.to_string()) => {}
            Err(err) => {
                error.get_or_insert_with(|| err.to_string());
                residual = true;
            }
        }
    }
    let sessions = if residual {
        vec![session.as_str().to_string()]
    } else {
        Vec::new()
    };
    (sessions, error)
}

pub(super) fn session_residuals_after_reap_many(
    transport: &dyn crate::transport::Transport,
    workspace: &Path,
    sessions: &[crate::transport::SessionName],
    check_primary_transport: bool,
) -> (Vec<String>, Option<String>) {
    let mut residuals = Vec::new();
    let mut error = None;
    for session in sessions {
        let (session_residuals, session_error) = session_residuals_after_reap(
            transport,
            workspace,
            session,
            check_primary_transport,
        );
        for residual in session_residuals {
            if !residuals.iter().any(|seen| seen == &residual) {
                residuals.push(residual);
            }
        }
        if let Some(session_error) = session_error {
            error.get_or_insert(session_error);
        }
    }
    (residuals, error)
}

/// PERF-6 C-①-2 + C-②-5: every residual round fetches ONE fresh snapshot (reap
/// changed the world) and re-derives the protected set from THAT snapshot; all
/// in-round consumers (match + tree walks) reuse it.
#[expect(clippy::too_many_arguments, reason = "preserve entry and native evidence across every residual sweep")]
pub(super) fn reap_workspace_process_residuals(
    workspace: &Path,
    state: &Value,
    root_pids: &[u32],
    transport: &dyn crate::transport::Transport,
    scope: ShutdownReapScope,
    probe_degraded: &mut bool,
    native_receipts: &[Value],
    entry_protection: &ShutdownProtection,
) {
    for _ in 0..5 {
        let round_table = shutdown_table_snapshot(workspace, probe_degraded, "residual_round");
        let mut protected = shutdown_protection_set(&round_table);
        protected.exemptions = entry_protection.exemptions.clone();
        protected.pids.extend(entry_protection.pids.iter().copied());
        protected.pgids.extend(entry_protection.pgids.iter().copied());
        if matches!(scope, ShutdownReapScope::ScopedTeam) {
            let Ok(panes) = transport.list_targets() else { return };
            let owned = state["session_name"].as_str().is_some_and(|name| session_ownership(
                workspace, state, transport, &crate::transport::SessionName::new(name), &panes) == SessionOwnership::Owned);
            protect_unverified_panes(&mut protected, state, &round_table, &panes, owned);
        }
        extend_protection_with_leader_panes(&mut protected, transport, state, &round_table);
        extend_protection_with_native_failures(&mut protected, native_receipts, transport, &round_table);
        let residuals =
            matched_processes(workspace, root_pids, &protected, &round_table);
        if residuals.is_empty() {
            return;
        }
        let residual_pids = residuals
            .iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>();
        reap_process_tree(
            workspace,
            state,
            &residual_pids,
            &protected,
            &round_table,
            &crate::event_log::EventLog::new(workspace),
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
