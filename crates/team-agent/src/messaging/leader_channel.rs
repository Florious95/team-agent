use std::path::Path;

use serde_json::Value;

use crate::codex_app_server::AppServerBinding;
use crate::model::pane_authority_refusal::PaneWorkspaceMismatchFacts;
use crate::transport::{PaneInfo, Transport};

/// Scope authority written by a fresh quick-start caller binding. It is distinct
/// from an operator-initiated explicit claim, but uses the same pane-instance
/// nonce and exact workspace checks at delivery.
pub(crate) const FRESH_CALLER_SCOPE_AUTHORITY: &str = "fresh_caller";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveLeaderChannel {
    DirectTmux(DirectTmuxLeaderChannel),
    CodexAppServer(AppServerBinding),
    #[cfg(unix)]
    Structured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectTmuxLeaderChannel {
    pub pane_id: String,
    pub tmux_socket: Option<String>,
    pub observed: PaneInfo,
    pub metadata_drift: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderChannelResolution {
    Live(LiveLeaderChannel),
    Unbound(LeaderChannelUnbound),
    ProbeFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderChannelUnbound {
    ReceiverNotAttached,
    TransportConflict,
    MissingPaneId,
    NonCanonicalTmuxSocket,
    EndpointMismatch,
    PaneNotLive,
    PaneWorkspaceMismatch(PaneWorkspaceMismatchFacts),
    AppServerBindingInvalid,
}

impl LeaderChannelUnbound {
    pub const fn reason_code(&self) -> &'static str {
        match self {
            Self::ReceiverNotAttached => "ReceiverNotAttached",
            Self::TransportConflict => "TransportConflict",
            Self::MissingPaneId => "MissingPaneId",
            Self::NonCanonicalTmuxSocket => "NonCanonicalTmuxSocket",
            Self::EndpointMismatch => "EndpointMismatch",
            Self::PaneNotLive => "PaneNotLive",
            Self::PaneWorkspaceMismatch(_) => "PaneWorkspaceMismatch",
            Self::AppServerBindingInvalid => "AppServerBindingInvalid",
        }
    }
}

/// Resolve the canonical receiver's live physical channel without mutating
/// ownership. For direct tmux, `(absolute socket, pane id)` plus an available
/// pane cwd inside the target workspace is the authority. Session/window/tty/
/// fingerprint are observations and can only report drift.
pub fn resolve_live_leader_channel(
    workspace: &Path,
    receiver: &Value,
    transport: &dyn Transport,
) -> LeaderChannelResolution {
    if crate::state::node_owner::is_node(receiver) {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::ReceiverNotAttached);
    }
    if receiver
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status != "attached")
    {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::ReceiverNotAttached);
    }
    if receiver_transport_conflicts(receiver) {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::TransportConflict);
    }
    #[cfg(unix)]
    if receiver.get("host").is_some() {
        return if crate::leader::start::rpc::process::live(workspace, receiver) {
            LeaderChannelResolution::Live(LiveLeaderChannel::Structured)
        } else {
            LeaderChannelResolution::ProbeFailed("structured leader not verified".into())
        };
    }
    #[cfg(unix)]
    if receiver.get("nested_worker").is_some() {
        return match crate::leader::start::rpc::probe(workspace, receiver) {
            Ok(_) => LeaderChannelResolution::Live(LiveLeaderChannel::Structured),
            Err(error) => LeaderChannelResolution::ProbeFailed(error),
        };
    }
    #[cfg(unix)]
    if crate::structured::managed(receiver) && receiver["mode"] != "direct_tmux" {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::TransportConflict);
    }
    if crate::codex_app_server::receiver_is_app_server(receiver) {
        return match crate::codex_app_server::binding_from_receiver(receiver) {
            Ok(binding) => {
                LeaderChannelResolution::Live(LiveLeaderChannel::CodexAppServer(binding))
            }
            Err(_) => {
                LeaderChannelResolution::Unbound(LeaderChannelUnbound::AppServerBindingInvalid)
            }
        };
    }

    let Some(pane_id) = receiver
        .get("pane_id")
        .and_then(Value::as_str)
        .filter(|pane| !pane.is_empty())
    else {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::MissingPaneId);
    };
    let tmux_socket = receiver
        .get("tmux_socket")
        .and_then(Value::as_str)
        .filter(|socket| !socket.is_empty());
    let transport_endpoint = transport.tmux_endpoint();
    if tmux_socket.is_some_and(|socket| !std::path::Path::new(socket).is_absolute()) {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::NonCanonicalTmuxSocket);
    }
    if let Some(expected) = tmux_socket {
        if transport_endpoint.as_deref() != Some(expected) {
            return LeaderChannelResolution::Unbound(LeaderChannelUnbound::EndpointMismatch);
        }
    }
    let targets = match transport.list_targets() {
        Ok(targets) => targets,
        Err(error) => return LeaderChannelResolution::ProbeFailed(error.to_string()),
    };
    let Some(observed) = targets
        .into_iter()
        .find(|target| target.pane_id.as_str() == pane_id)
    else {
        return LeaderChannelResolution::Unbound(LeaderChannelUnbound::PaneNotLive);
    };
    if let Some(observed_pane_workspace) = observed.current_path.clone() {
        if !path_is_in_workspace(&observed_pane_workspace, workspace)
            && !scoped_authority_matches(workspace, receiver, &observed)
        {
            return LeaderChannelResolution::Unbound(LeaderChannelUnbound::PaneWorkspaceMismatch(
                PaneWorkspaceMismatchFacts {
                    requested_workspace: canonical_path(workspace),
                    observed_pane_id: observed.pane_id.as_str().to_string(),
                    observed_pane_workspace,
                    endpoint: transport_endpoint.unwrap_or_else(|| "default".to_string()),
                },
            ));
        }
    }
    #[cfg(unix)]
    if crate::structured::managed(receiver) {
        if observed.pane_pid != crate::lifecycle::carrier::pane_pid(receiver)
            || !string_field(receiver, "binding_nonce").is_some_and(|nonce| {
                observed
                    .leader_env
                    .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                    .is_some_and(|live| live == nonce)
            })
        {
            return LeaderChannelResolution::Unbound(LeaderChannelUnbound::PaneNotLive);
        }
        if let Err(error) = crate::leader::start::rpc::probe(workspace, receiver) {
            return LeaderChannelResolution::ProbeFailed(error);
        }
    }
    let metadata_drift = receiver_metadata_drift(receiver, &observed);
    LeaderChannelResolution::Live(LiveLeaderChannel::DirectTmux(DirectTmuxLeaderChannel {
        pane_id: pane_id.to_string(),
        tmux_socket: tmux_socket.map(str::to_string),
        observed,
        metadata_drift,
    }))
}

fn scoped_authority_matches(
    workspace: &Path,
    receiver: &Value,
    observed: &PaneInfo,
) -> bool {
    let authority = string_field(receiver, "scope_authority");
    if !matches!(
        authority,
        Some("explicit_claim") | Some(FRESH_CALLER_SCOPE_AUTHORITY)
    ) {
        return false;
    }
    let Some(authorized_workspace) = string_field(receiver, "authorized_team_workspace") else {
        return false;
    };
    if canonical_path(Path::new(authorized_workspace)) != canonical_path(workspace) {
        return false;
    }
    let Some(recorded_nonce) = string_field(receiver, "binding_nonce") else {
        return false;
    };
    observed
        .leader_env
        .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
        .filter(|nonce| !nonce.is_empty())
        .is_some_and(|live_nonce| live_nonce == recorded_nonce)
}

pub(crate) fn path_is_in_workspace(path: &Path, workspace: &Path) -> bool {
    let path = canonical_path(path);
    let workspace = canonical_path(workspace);
    path == workspace || path.starts_with(workspace)
}

fn canonical_path(path: &Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn receiver_transport_conflicts(receiver: &Value) -> bool {
    let mode = receiver.get("mode").and_then(Value::as_str);
    let transport_kind = receiver.get("transport_kind").and_then(Value::as_str);
    matches!((mode, transport_kind), (Some(mode), Some(kind)) if !mode.is_empty() && !kind.is_empty() && mode != kind)
}

fn receiver_metadata_drift(receiver: &Value, observed: &PaneInfo) -> Vec<&'static str> {
    let mut drift = Vec::new();
    if string_field(receiver, "session_name")
        .is_some_and(|expected| expected != observed.session.as_str())
    {
        drift.push("session_name");
    }
    if string_field(receiver, "window_name").is_some_and(|expected| {
        observed.window_name.as_ref().map(|value| value.as_str()) != Some(expected)
    }) {
        drift.push("window_name");
    }
    if string_field(receiver, "pane_tty")
        .is_some_and(|expected| observed.tty.as_deref() != Some(expected))
    {
        drift.push("pane_tty");
    }
    let observed_fingerprint = format!(
        "{}|{}|{}|{}",
        observed.session.as_str(),
        observed
            .window_index
            .map_or_else(String::new, |value| value.to_string()),
        observed
            .pane_index
            .map_or_else(String::new, |value| value.to_string()),
        observed.tty.as_deref().unwrap_or("")
    );
    if string_field(receiver, "fingerprint")
        .is_some_and(|expected| expected != observed_fingerprint)
    {
        drift.push("fingerprint");
    }
    drift
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod claim_rework_live_tests {
    use super::*;
    use crate::transport::test_support::OfflineTransport;
    use crate::transport::{PaneId, PaneInfo, SessionName};
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn pending_receiver_is_not_a_live_channel() -> crate::TestResult {
        let workspace = PathBuf::from("/tmp/claim-rework-a3-pending");
        let receiver = json!({
            "mode": "direct_tmux",
            "status": "pending",
            "pane_id": "%1",
            "tmux_socket": "/tmp/ta-offline.sock"
        });
        let transport = OfflineTransport::default().with_tmux_endpoint("/tmp/ta-offline.sock");
        match resolve_live_leader_channel(&workspace, &receiver, &transport) {
            LeaderChannelResolution::Unbound(LeaderChannelUnbound::ReceiverNotAttached) => {}
            other => return Err(format!("pending seed must not be live; got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn dead_pane_with_matching_endpoint_is_pane_not_live() -> crate::TestResult {
        let workspace = PathBuf::from("/tmp/claim-rework-a3-dead");
        let endpoint = "/tmp/ta-claim-rework-a3.sock";
        let receiver = json!({
            "mode": "direct_tmux",
            "status": "attached",
            "pane_id": "%missing",
            "tmux_socket": endpoint
        });
        let transport = OfflineTransport::default()
            .with_tmux_endpoint(endpoint)
            .with_targets(vec![PaneInfo {
                pane_id: PaneId::new("%other"),
                session: SessionName::new("team"),
                window_index: None,
                window_name: None,
                pane_index: None,
                tty: None,
                current_command: None,
                current_path: None,
                active: true,
                pane_pid: None,
                leader_env: Default::default(),
            }]);
        match resolve_live_leader_channel(&workspace, &receiver, &transport) {
            LeaderChannelResolution::Unbound(LeaderChannelUnbound::PaneNotLive) => {}
            other => return Err(format!("matching endpoint + missing pane must be PaneNotLive; got {other:?}").into()),
        }
        Ok(())
    }
}
