use super::shutdown::{anchor_sessions_from_state, legacy_worker_tmux_endpoint};
use super::shutdown_anchor::path_is_under;
use super::errors::tmux_absent_error;
use std::path::{Path, PathBuf};
use serde_json::{Value, json};

#[derive(Debug, Default)]
pub(super) struct ShutdownSocketCleanup {
    pub(super) killed_sessions: Vec<crate::transport::SessionName>,
    pub(super) spared_sessions: Vec<crate::transport::SessionName>,
    pub(super) error: Option<String>,
}

#[derive(Debug)]
pub(super) struct OwnedShutdownEndpoint {
    pub(super) endpoint: String,
    pub(super) socket_file: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub(super) struct OwnedEndpointCleanup {
    pub(super) residual_files: Vec<String>,
    pub(super) removed_files: Vec<String>,
    pub(super) skipped_files: Vec<String>,
    pub(super) remaining_sessions: Vec<String>,
    pub(super) error: Option<String>,
}

pub(super) fn push_unique_session(
    sessions: &mut Vec<crate::transport::SessionName>,
    session: crate::transport::SessionName,
) {
    if !sessions
        .iter()
        .any(|existing| existing.as_str() == session.as_str())
    {
        sessions.push(session);
    }
}

pub(super) fn bare_shutdown_socket_cleanup(
    workspace: &Path,
    transport: &dyn crate::transport::Transport,
    state: &Value,
    event_log: &crate::event_log::EventLog,
    native_failed_panes: &std::collections::BTreeSet<String>,
) -> ShutdownSocketCleanup {
    // A bare shutdown is scoped to sessions registered in state.  Never turn a
    // socket-wide enumeration into an authorization decision: a shared/default
    // tmux socket may contain unrelated teams and the absence of a marker is
    // deliberately treated as Unknown.
    let mut candidates = Vec::new();
    if let Some(session) = state
        .get("session_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        candidates.push(crate::transport::SessionName::new(session));
    }
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for team in teams.values() {
            if let Some(session) = team
                .get("session_name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
            {
                let session = crate::transport::SessionName::new(session);
                if !candidates.iter().any(|existing| existing == &session) {
                    candidates.push(session);
                }
            }
        }
    }
    let targets = match transport.list_targets() {
        Ok(targets) => targets,
        Err(error) => {
            return ShutdownSocketCleanup {
                error: Some(format!("session ownership probe failed: {error}")),
                ..ShutdownSocketCleanup::default()
            }
        }
    };
    let protected_sessions = anchor_sessions_from_state(
        state,
        transport.tmux_endpoint().as_deref(),
        &targets,
        event_log,
    );
    let mut result = ShutdownSocketCleanup::default();
    for session in candidates {
        if protected_sessions.contains(session.as_str()) || targets.iter().any(|target|
            target.session == session && native_failed_panes.contains(target.pane_id.as_str())) {
            push_unique_session(&mut result.spared_sessions, session);
            continue;
        }
        match session_ownership(workspace, state, transport, &session, &targets) {
            SessionOwnership::Owned => {
                let target = vec![session.as_str().to_string()];
                if let Err(error) = crate::kill_audit::pre_kill_audit_scoped(
                    event_log,
                    transport,
                    "shutdown.state_owned_session",
                    crate::kill_audit::KILL_SESSION,
                    &target,
                    workspace,
                    state_for_session(state, session.as_str())
                        .and_then(|identity| identity.get("team_key").and_then(Value::as_str)),
                    state_for_session(state, session.as_str()).and_then(state_generation),
                    "session_marker+state_session+pane_path",
                    "positive workspace/team ownership",
                ) {
                    result
                        .error
                        .get_or_insert_with(|| format!("pre-kill audit failed: {error}"));
                } else if let Err(error) = transport.kill_session(&session) {
                    if !tmux_absent_error(&error.to_string()) {
                        result.error.get_or_insert_with(|| error.to_string());
                    }
                } else {
                    result.killed_sessions.push(session);
                }
            }
            SessionOwnership::Foreign => {
                push_unique_session(&mut result.spared_sessions, session);
            }
            SessionOwnership::Unknown => {
                push_unique_session(&mut result.spared_sessions, session);
                result.error.get_or_insert_with(|| {
                    "session ownership is unknown; destructive cleanup refused".to_string()
                });
            }
            SessionOwnership::Gone => {}
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionOwnership {
    Owned,
    Foreign,
    Unknown,
    Gone,
}

pub(super) fn state_generation(state: &Value) -> Option<&str> {
    crate::state::projection::session_generation(state)
}

pub(super) fn state_for_session<'a>(state: &'a Value, session: &str) -> Option<&'a Value> {
    if state.get("session_name").and_then(Value::as_str) == Some(session) {
        return Some(state);
    }
    state
        .get("teams")
        .and_then(Value::as_object)
        .and_then(|teams| {
            teams
                .values()
                .find_map(|team| state_for_session(team, session))
        })
}

pub(super) fn session_ownership(
    workspace: &Path,
    state: &Value,
    transport: &dyn crate::transport::Transport,
    session: &crate::transport::SessionName,
    targets: &[crate::transport::PaneInfo],
) -> SessionOwnership {
    let identity_state = state_for_session(state, session.as_str()).unwrap_or(state);
    let session_targets = targets
        .iter()
        .filter(|target| target.session.as_str() == session.as_str())
        .collect::<Vec<_>>();
    if session_targets.is_empty() {
        return SessionOwnership::Gone;
    }
    let owner = match transport.session_owner(session) {
        Ok(Some(owner)) => owner,
        Ok(None) | Err(_) => return SessionOwnership::Unknown,
    };
    let canonical = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
        .to_string_lossy()
        .to_string();
    if owner.workspace != canonical {
        return SessionOwnership::Foreign;
    }
    let Some(expected_team) = identity_state
        .get("team_key")
        .or_else(|| identity_state.get("active_team_key"))
        .and_then(Value::as_str)
        .filter(|team| !team.is_empty())
    else {
        return SessionOwnership::Unknown;
    };
    if owner.team != expected_team {
        return SessionOwnership::Foreign;
    }
    let Some(expected_generation) =
        state_generation(identity_state).filter(|generation| !generation.is_empty())
    else {
        return SessionOwnership::Unknown;
    };
    if owner.generation != expected_generation {
        return SessionOwnership::Foreign;
    }
    for target in session_targets {
        if target
            .current_path
            .as_ref()
            .is_some_and(|path| path_is_under(path.as_path(), workspace))
        {
            continue;
        }
        // An exited keepalive has no cwd or live process. Exempt only the
        // internal anchor, with native positive dead-pane proof, AFTER the
        // session workspace/team/generation ownership gates above.
        let dead_anchor = target
            .current_path
            .as_ref()
            .is_none_or(|path| path.as_os_str().is_empty())
            && target.window_name.as_ref().is_some_and(|window| {
                window.as_str() == crate::tmux_backend::KEEPALIVE_WINDOW_NAME
            })
            && matches!(transport.pane_is_dead(&target.pane_id), Ok(Some(true)));
        if !dead_anchor {
            return SessionOwnership::Unknown;
        }
    }
    SessionOwnership::Owned
}

fn state_uses_external_leader(state: &Value) -> bool {
    crate::state::projection::state_is_external_leader(state)
}

pub(super) fn owned_shutdown_endpoint(
    workspace: &Path,
    state: &Value,
    transport: &dyn crate::transport::Transport,
) -> Option<OwnedShutdownEndpoint> {
    if state_uses_external_leader(state) {
        return None;
    }
    if state.get("tmux_socket_source").and_then(Value::as_str) == Some("leader_env") {
        return None;
    }
    let endpoint = legacy_worker_tmux_endpoint(state)
        .map(str::to_string)
        .or_else(|| transport.tmux_endpoint())
        .unwrap_or_else(|| crate::tmux_backend::socket_name_for_workspace(workspace));
    if endpoint.is_empty() || endpoint == "default" {
        return None;
    }
    let workspace_socket = crate::tmux_backend::socket_name_for_workspace(workspace);
    let source = state.get("tmux_socket_source").and_then(Value::as_str);
    let owned = (source == Some("workspace") || source.is_none())
        && endpoint_matches_workspace_socket(&endpoint, workspace, &workspace_socket);
    if !owned {
        return None;
    }
    let socket_file = socket_file_for_endpoint(&endpoint);
    if socket_file.as_ref().and_then(|path| path.file_name())
        != Some(std::ffi::OsStr::new(&workspace_socket))
    {
        return None;
    }
    Some(OwnedShutdownEndpoint {
        endpoint,
        socket_file,
    })
}

fn endpoint_matches_workspace_socket(
    endpoint: &str,
    workspace: &Path,
    workspace_socket: &str,
) -> bool {
    if endpoint == workspace_socket {
        return true;
    }
    let Some(workspace_path) = crate::tmux_backend::socket_path_for_workspace(workspace) else {
        return false;
    };
    Path::new(endpoint) == workspace_path
}

pub(super) fn socket_file_for_endpoint(endpoint: &str) -> Option<PathBuf> {
    if Path::new(endpoint).is_absolute() {
        Some(PathBuf::from(endpoint))
    } else {
        crate::tmux_backend::socket_path_for_name(endpoint)
    }
}

pub(super) fn cleanup_owned_empty_endpoint(
    transport: &dyn crate::transport::Transport,
    endpoint: &OwnedShutdownEndpoint,
    event_log: &crate::event_log::EventLog,
) -> OwnedEndpointCleanup {
    let mut cleanup = OwnedEndpointCleanup::default();
    let targets = match transport.list_targets() {
        Ok(targets) => targets,
        Err(error) => {
            cleanup.error = Some(format!("owned endpoint session probe failed: {error}"));
            if let Some(path) = endpoint.socket_file.as_ref() {
                cleanup.skipped_files.push(path.display().to_string());
                cleanup.residual_files.push(path.display().to_string());
            }
            return cleanup;
        }
    };
    cleanup.remaining_sessions = targets
        .into_iter()
        .map(|pane| pane.session.as_str().to_string())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if !cleanup.remaining_sessions.is_empty() {
        if let Some(path) = endpoint.socket_file.as_ref() {
            cleanup.skipped_files.push(path.display().to_string());
        }
        let _ = event_log.write(
            "shutdown.owned_endpoint_cleanup_skipped",
            json!({
                "endpoint": endpoint.endpoint,
                "reason": "sessions_remain",
                "remaining_sessions": cleanup.remaining_sessions.clone(),
                "skipped_files": cleanup.skipped_files.clone(),
            }),
        );
        return cleanup;
    }
    // Empty enumeration is not server-death proof. Never kill-server:
    // remove only the exact workspace socket after an independent refused
    // nonblocking connection and fresh owned parent/socket inode fences.
    #[cfg(unix)]
    if let Some(path) = endpoint.socket_file.as_ref() {
        use crate::cli::shutdown_socket::{remove_dead_socket, SocketCleanup};
        match remove_dead_socket(path) {
            Ok(SocketCleanup::Removed) => {
                cleanup.removed_files.push(path.display().to_string());
            }
            Ok(SocketCleanup::Absent) => {}
            Ok(SocketCleanup::Preserved) => {
                cleanup.skipped_files.push(path.display().to_string());
                cleanup.residual_files.push(path.display().to_string());
            }
            Err(error) => {
                cleanup.skipped_files.push(path.display().to_string());
                cleanup.residual_files.push(path.display().to_string());
                cleanup.error = Some(format!("owned socket cleanup refused: {error}"));
            }
        }
    }
    let _ = event_log.write(
        "shutdown.owned_endpoint_cleanup",
        json!({
            "endpoint": endpoint.endpoint,
            "removed_files": cleanup.removed_files,
            "skipped_files": cleanup.skipped_files,
            "residual_files": cleanup.residual_files,
            "error": cleanup.error,
        }),
    );
    cleanup
}
