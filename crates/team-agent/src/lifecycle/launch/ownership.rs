//! ---
//! purpose: 生命周期操作前的 owner 门，判断调用方是否有权动这个团队
//! contract:
//!   provides:
//!     - name: ensure_owner_allowed
//!       what: 读 runtime state 后过 owner 门
//!     - name: ensure_owner_allowed_for_state
//!       what: 对给定 state 过 owner 门，席位对自己的操作直接放行
//!     - name: state_path
//!       what: 给出该 workspace 的 runtime state 路径
//!   depends:
//!     - crate::state::owner_gate
//!     - crate::state::identity
//!     - crate::state::projection
//!     - crate::state::persist
//! boundary:
//!   - 只判权限，不改 state
//!   - 本文件的 pane 存活探针恒报存活，存活判定不在这一层
//! maturity: wired
//! ---
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::lifecycle::*;
use crate::model::enums::{AuthMode, PaneLiveness, Provider, ProviderEffort};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value};
use crate::state::persist::load_runtime_state;
use crate::transport::{PaneId, SessionName, Target, Transport, WindowName};

use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};

use super::*;

/// ---
/// purpose: 对给定 state 过 owner 门
/// params:
///   target_role: 操作目标席位；调用方就是该席位且团队相符时直接放行
/// returns: 通过返回空值
/// errors: 取调用方身份失败返回 StatePersist，owner 门给出拒绝理由时返回 OwnerRefused
/// ---
pub(crate) fn ensure_owner_allowed_for_state(
    state: &serde_json::Value,
    target_role: Option<&AgentId>,
) -> Result<(), LifecycleError> {
    struct NoopLiveness;
    impl crate::state::owner_gate::PaneLivenessProbe for NoopLiveness {
        fn liveness(&self, _pane_id: &str) -> crate::model::enums::PaneLiveness {
            crate::model::enums::PaneLiveness::Live
        }
    }

    let target_team = state["active_team_key"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| crate::state::projection::team_state_key(state));
    if crate::state::node_owner::caller().is_some() {
        if crate::state::node_owner::is_node(&state["team_owner"]) || crate::leader::lease::vacant(state) {
            return Ok(());
        }
        return Err(LifecycleError::OwnerRefused("team_owner_mismatch".into()));
    }
    if crate::state::node_owner::is_node(&state["team_owner"]) {
        return Err(LifecycleError::OwnerRefused("team_owner_mismatch".into()));
    }
    let binding = crate::state::caller::from_state(state)
        .map_err(|error| LifecycleError::OwnerRefused(error.into()))?;
    if binding.member.as_ref().is_some_and(|seat| {
        seat.team == target_team && target_role.is_some_and(|role| role.as_str() == seat.agent)
    }) {
        return Ok(());
    }
    #[cfg(unix)]
    if state["team_owner"].get("host").is_some() {
        if binding.member.is_none()
            && (binding.managed_team.as_deref() == Some(&target_team)
                || binding.retained.contains(&target_team))
        {
            return Ok(());
        }
        return Err(LifecycleError::OwnerRefused("team_owner_mismatch".into()));
    }
    let mut caller = crate::state::identity::caller_identity_from_env(
        Some(state),
        &crate::state::identity::SystemEnv,
        Some(&target_team),
        None,
    )
    .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    let is_worker = binding.member.is_some();
    if let Some((socket, pane)) = binding.terminal {
        caller.tmux_socket = Some(socket);
        caller.pane_id = pane.pane_id.as_str().to_string();
    }
    if let Some(refusal) =
        crate::state::owner_gate::check_team_owner(state, &caller, is_worker, &NoopLiveness)
    {
        return Err(LifecycleError::OwnerRefused(refusal.to_string()));
    }
    Ok(())
}

/// Ancestors receive stop authority only; start/restart and peer authority stay unchanged.
pub(crate) fn ensure_stop_owner_allowed_for_state(
    state: &serde_json::Value,
    target_role: Option<&AgentId>,
) -> Result<(), LifecycleError> {
    let direct = ensure_owner_allowed_for_state(state, target_role);
    if direct.is_ok() || crate::state::node_owner::caller().is_some() || crate::state::node_owner::is_node(&state["team_owner"]) {
        return direct;
    }
    let Ok(binding) = crate::state::caller::from_state(state) else {
        return direct;
    };
    let Some((endpoint, info)) = binding.terminal else {
        return direct;
    };
    let team = crate::state::projection::team_state_key(state);
    let Ok(ancestors) = crate::state::owner_gate::team_ancestors(state, &team) else {
        return direct;
    };
    if !binding
        .leaders
        .iter()
        .any(|leader| ancestors.contains(&leader.team))
    {
        return direct;
    }
    let mut caller = crate::state::identity::caller_identity_from_env(
        Some(state),
        &crate::state::identity::SystemEnv,
        Some(&team),
        None,
    )
    .map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
    caller.pane_id = info.pane_id.as_str().to_string();
    caller.tmux_socket = Some(endpoint.clone());
    struct LiveCaller(crate::tmux_backend::TmuxBackend);
    impl crate::state::owner_gate::PaneLivenessProbe for LiveCaller {
        fn liveness(&self, pane: &str) -> PaneLiveness {
            self.0
                .liveness(&PaneId::new(pane))
                .unwrap_or(PaneLiveness::Unknown)
        }
    }
    let probe = LiveCaller(crate::tmux_backend::TmuxBackend::for_tmux_endpoint(
        &endpoint,
    ));
    if crate::state::owner_gate::ancestor_owner_allowed(
        state,
        &team,
        &caller,
        &endpoint,
        info.pane_id.as_str(),
        &probe,
    ) {
        Ok(())
    } else {
        direct
    }
}
