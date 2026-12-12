//! Durable, fail-closed observation immediately before destructive transport calls.

use std::path::Path;

use serde_json::{json, Value};

use crate::event_log::{EventLog, EventLogError};
use crate::transport::{BackendKind, Transport};

pub(crate) const KILL_SESSION: &str = "kill-session";

pub(crate) fn pre_kill_audit(
    event_log: &EventLog,
    transport: &dyn Transport,
    caller: &str,
    action: &str,
    targets: &[String],
) -> Result<(), EventLogError> {
    let endpoint = transport.tmux_endpoint();
    let argv = destructive_argv(transport.kind(), endpoint.as_deref(), action, targets);
    event_log.write(
        "transport.pre_kill_audit",
        json!({
            "phase": "pre_call",
            "caller": caller,
            "caller_pid": std::process::id(),
            "action": action,
            "argv": argv,
            "endpoint": endpoint,
            "targets": targets,
            "workspace": Value::Null,
            "team": Value::Null,
            "generation": Value::Null,
            "owner_evidence": "legacy_unscoped",
            "reason": "legacy_callsite",
        }),
    )?;
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "record each scope and ownership field at the destructive call site")]
pub(crate) fn pre_kill_audit_scoped(
    event_log: &EventLog,
    transport: &dyn Transport,
    caller: &str,
    action: &str,
    targets: &[String],
    workspace: &Path,
    team: Option<&str>,
    generation: Option<&str>,
    owner_evidence: &str,
    reason: &str,
) -> Result<(), EventLogError> {
    let endpoint = transport.tmux_endpoint();
    let argv = destructive_argv(transport.kind(), endpoint.as_deref(), action, targets);
    event_log.write(
        "transport.pre_kill_audit",
        json!({
            "phase": "pre_call",
            "caller": caller,
            "caller_pid": std::process::id(),
            "action": action,
            "argv": argv,
            "endpoint": endpoint,
            "targets": targets,
            "workspace": workspace.to_string_lossy(),
            "team": team,
            "generation": generation,
            "owner_evidence": owner_evidence,
            "reason": reason,
        }),
    )?;
    Ok(())
}

/// Keep the seat retirement audit and its exact transport target inseparable.
pub(crate) fn kill_seat_target(
    workspace: &Path,
    transport: &dyn Transport,
    caller: &str,
    target: &crate::transport::Target,
) -> Result<(), crate::transport::TransportError> {
    use crate::transport::Target;
    let (action, resolved) = match target {
        Target::Pane(_) => ("kill-pane", target.clone()),
        Target::SessionWindow { session, window } => ("kill-window", transport.resolve_window_target(session, window)?),
    };
    pre_kill_audit(&EventLog::new(workspace), transport, caller, action, &[resolved.to_string()])
        .map_err(|error| std::io::Error::other(format!("pre-kill audit failed: {error}")))?;
    match target {
        Target::Pane(pane) => transport.kill_pane(pane),
        Target::SessionWindow { .. } => transport.kill_window(&resolved),
    }
}

#[expect(clippy::too_many_arguments, reason = "record each scope and ownership field before signaling")]
pub(crate) fn pre_signal_audit(
    event_log: &EventLog, caller: &str, targets: &[String], workspace: &Path,
    team: Option<&str>, generation: Option<&str>, owner_evidence: &str, reason: &str,
) -> Result<(), EventLogError> {
    event_log.write("transport.pre_kill_audit", json!({
        "phase": "pre_call", "caller": caller, "caller_pid": std::process::id(),
        "action": "signal-pid", "endpoint": Value::Null, "targets": targets,
        "workspace": workspace.to_string_lossy(), "team": team, "generation": generation,
        "owner_evidence": owner_evidence, "reason": reason,
    }))?;
    Ok(())
}

fn destructive_argv(
    kind: BackendKind,
    endpoint: Option<&str>,
    action: &str,
    targets: &[String],
) -> Vec<String> {
    let mut argv = if kind == BackendKind::Tmux {
        let mut argv = vec!["tmux".to_string()];
        if let Some(endpoint) = endpoint.filter(|endpoint| !endpoint.is_empty()) {
            if endpoint != "default" {
                argv.push(if Path::new(endpoint).is_absolute() {
                    "-S".to_string()
                } else {
                    "-L".to_string()
                });
                argv.push(endpoint.to_string());
            }
        }
        argv
    } else {
        vec![format!("{kind:?}").to_ascii_lowercase()]
    };
    argv.push(action.to_string());
    if matches!(action, KILL_SESSION | "kill-pane") || (kind == BackendKind::Tmux && action == "kill-window") {
        for target in targets {
            argv.push("-t".to_string());
            argv.push(if kind == BackendKind::Tmux && action == KILL_SESSION {
                crate::transport::tmux_session_target(target)
            } else { target.clone() });
        }
    }
    argv
}
