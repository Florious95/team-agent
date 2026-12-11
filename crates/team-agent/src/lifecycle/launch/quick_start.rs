//! ---
//! purpose: 零配置一键起队入口，编译角色目录、起全队、判嵌套层级并给出 attach 指引
//! contract:
//!   provides:
//!     - name: quick_start
//!       what: 由角色目录一键起队
//!     - name: quick_start_in_workspace_with_backend
//!       what: 带 transport 后端选择的起队入口
//!     - name: quick_start_with_transport_in_workspace
//!       what: 起队的实体实现，含 leader pane 校验、层级门与已有 runtime 的早退
//!   depends:
//!     - crate::compiler
//!     - crate::state::persist
//!     - crate::transport_factory
//!     - crate::lifecycle::launch::identity
//!     - crate::lifecycle::launch::quick_start_transport
//! boundary:
//!   - 只管初次起队，已有 runtime 时给出 restart 指引而不接管
//!   - 显式指定非 tmux 后端时不静默退回 tmux，不可用就如实报错
//!   - 团队嵌套超过两层直接拒绝
//! maturity: wired
//! ---
#[cfg(test)]
#[path = "../../../tests/support/hermetic.rs"]
mod hermetic;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::lifecycle::*;
use crate::model::enums::{AuthMode, PaneLiveness, Provider, ProviderEffort};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value};
use crate::state::persist::load_runtime_state;
use crate::transport::{PaneField, PaneId, SessionName, Target, Transport, WindowName};

use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};

use super::*;

trait FreshQuickStartLeaderBindingOps {
    fn caller_pane(&mut self) -> Option<String>;
    fn caller_resolution(&mut self) -> crate::layout::worker_env::CallerProviderResolution {
        crate::layout::worker_env::CallerProviderResolution::Absent
    }
    fn explicit_provider(&mut self) -> Option<String>;
    fn tmux_endpoint(&mut self) -> Option<String>;
    fn observe_command(&mut self, pane: &PaneId) -> Option<String>;
    fn attach(
        &mut self,
        workspace: &Path,
        state: &mut serde_json::Value,
        pane: &PaneId,
        provider: crate::provider::Provider,
    ) -> bool;
    fn attach_failure_reason(&self) -> Option<&'static str> {
        None
    }
    fn attach_cas_conflict(&self) -> bool {
        false
    }
    fn applied_grant(&self) -> Option<(serde_json::Value, serde_json::Value)> {
        None
    }
    fn registry_receipt(&self) -> Option<crate::leader::registry::RegistryWriteReceipt> {
        None
    }
    fn register(&mut self, workspace: &Path, team_key: &str) -> bool;
    fn register_failure_reason(&self) -> Option<&'static str> {
        None
    }
    fn canonical_readback(&mut self, workspace: &Path, team_key: &str) -> bool;
    fn readback_failure_reason(&self) -> Option<&'static str> {
        None
    }
    fn frozen_seed_receipt(&self) -> Option<(serde_json::Value, serde_json::Value)> {
        None
    }
    fn this_attempt_extra_state_keys(&self) -> Vec<&'static str> {
        Vec::new()
    }
}

struct RuntimeFreshQuickStartLeaderBindingOps<'a> {
    transport: &'a dyn Transport,
    last_failure_reason: Option<&'static str>,
    cas_conflict: bool,
    applied_grant: Option<(serde_json::Value, serde_json::Value)>,
    registry_receipt: Option<crate::leader::registry::RegistryWriteReceipt>,
    frozen_owner: Option<serde_json::Value>,
    frozen_receiver: Option<serde_json::Value>,
    nonce_writer:
        Option<&'a dyn Fn(&str, &PaneId, &str) -> Result<String, crate::leader::LeaderError>>,
}

impl FreshQuickStartLeaderBindingOps for RuntimeFreshQuickStartLeaderBindingOps<'_> {
    fn caller_pane(&mut self) -> Option<String> {
        std::env::var("TMUX_PANE")
            .ok()
            .filter(|pane| !pane.is_empty())
    }

    fn caller_resolution(&mut self) -> crate::layout::worker_env::CallerProviderResolution {
        let current_pane = std::env::var("TMUX_PANE")
            .ok()
            .filter(|pane| !pane.is_empty());
        let current_endpoint = crate::tmux_backend::socket_name_from_tmux_env();
        crate::layout::worker_env::caller_provider_resolution(
            current_pane.as_deref(),
            current_endpoint.as_deref(),
            self.tmux_endpoint().as_deref(),
        )
    }

    fn explicit_provider(&mut self) -> Option<String> {
        std::env::var("TEAM_AGENT_LEADER_PROVIDER")
            .ok()
            .filter(|provider| !provider.is_empty())
    }

    fn tmux_endpoint(&mut self) -> Option<String> {
        caller_tmux_endpoint(self.transport)
    }

    fn observe_command(&mut self, pane: &PaneId) -> Option<String> {
        query_caller_pane_command(self.transport, pane)
    }

    fn attach(
        &mut self,
        workspace: &Path,
        state: &mut serde_json::Value,
        pane: &PaneId,
        provider: crate::provider::Provider,
    ) -> bool {
        self.cas_conflict = false;
        self.applied_grant = None;
        self.registry_receipt = None;
        let event_log = crate::event_log::EventLog::new(workspace);
        let targets = match list_caller_targets(self.transport) {
            Ok(targets) => targets,
            Err(_) => {
                self.last_failure_reason = Some("caller_pane_unobservable");
                return false;
            }
        };
        let Some(mut caller_target) = targets
            .into_iter()
            .find(|target| target.pane_id.as_str() == pane.as_str())
        else {
            self.last_failure_reason = Some("caller_pane_not_live");
            return false;
        };
        if caller_target
            .current_path
            .as_ref()
            .is_none_or(|path| path.as_os_str().is_empty())
        {
            self.last_failure_reason = Some("caller_cwd_unobservable");
            return false;
        }
        if caller_target.current_command.is_none() {
            caller_target.current_command = self.observe_command(pane);
        }
        let expected_owner = self
            .frozen_owner
            .clone()
            .or_else(|| state.get("team_owner").cloned());
        let expected_receiver = self
            .frozen_receiver
            .clone()
            .or_else(|| state.get("leader_receiver").cloned());
        match crate::leader::attach_leader_to_state_with_target_and_controls(
            workspace,
            state,
            Some(pane),
            provider,
            &event_log,
            crate::leader::LeaseSource::QuickStart,
            true,
            Some(&caller_target),
            expected_owner.as_ref(),
            expected_receiver.as_ref(),
            self.nonce_writer,
        ) {
            Ok((receiver, _)) => {
                let owner = state.get("team_owner").cloned();
                let receiver = serde_json::to_value(receiver).ok();
                self.applied_grant = owner.zip(receiver);
                self.last_failure_reason = None;
                true
            }
            Err(error) => {
                let (error, applied_grant) = error.into_parts();
                self.applied_grant = applied_grant.map(|grant| (grant.owner, grant.receiver));
                self.cas_conflict = match &error {
                    crate::leader::LeaderError::State(crate::state::StateError::SaveConflict(
                        _,
                    )) => true,
                    _ => false,
                };
                self.last_failure_reason = Some(if self.cas_conflict {
                    "attach_cas_conflict"
                } else {
                    match &error {
                        crate::leader::LeaderError::Validation(_) => "attach_validation_failed",
                        crate::leader::LeaderError::Tmux(_) => "attach_transport_failed",
                        crate::leader::LeaderError::State(_) => "attach_state_failed",
                        crate::leader::LeaderError::Identity(_) => "attach_identity_failed",
                        crate::leader::LeaderError::Io(_)
                        | crate::leader::LeaderError::Json(_)
                        | crate::leader::LeaderError::Start(_)
                        | crate::leader::LeaderError::Prompt(_) => "attach_failed",
                        crate::leader::LeaderError::EventLog(_) => "attach_event_log_failed",
                        crate::leader::LeaderError::Messaging(_) => "attach_watcher_failed",
                    }
                });
                false
            }
        }
    }

    fn attach_failure_reason(&self) -> Option<&'static str> {
        self.last_failure_reason
    }

    fn attach_cas_conflict(&self) -> bool {
        self.cas_conflict
    }

    fn applied_grant(&self) -> Option<(serde_json::Value, serde_json::Value)> {
        self.applied_grant.clone()
    }

    fn registry_receipt(&self) -> Option<crate::leader::registry::RegistryWriteReceipt> {
        self.registry_receipt.clone()
    }

    fn register(&mut self, workspace: &Path, team_key: &str) -> bool {
        match crate::leader::registry::register_binding_from_state_best_effort(
            workspace,
            Some(team_key),
            "quick-start",
        ) {
            Some(outcome) if outcome.status == "registered" && outcome.path.is_some() => {
                self.registry_receipt = outcome.receipt;
                self.last_failure_reason = None;
                true
            }
            Some(outcome) => {
                self.last_failure_reason = Some(if outcome.status == "write_failed" {
                    "registry_write_failed"
                } else {
                    "registry_registration_failed"
                });
                false
            }
            None => {
                self.last_failure_reason = Some("registry_state_unavailable");
                false
            }
        }
    }

    fn register_failure_reason(&self) -> Option<&'static str> {
        self.last_failure_reason
    }

    fn canonical_readback(&mut self, workspace: &Path, team_key: &str) -> bool {
        let class = crate::lifecycle::launch::classify_leader_binding(workspace, team_key);
        if class != super::LeaderBindingClass::Attached {
            self.last_failure_reason = Some(match class {
                super::LeaderBindingClass::IndexMissing => "registry_readback_unavailable",
                super::LeaderBindingClass::Unknown => "receiver_live_channel_unavailable",
                super::LeaderBindingClass::Unbound => "receiver_missing",
                super::LeaderBindingClass::Attached => "registry_identity_mismatch",
            });
            return false;
        }
        let Ok(resolved) =
            crate::state::projection::resolve_runtime_team_scope(workspace, Some(team_key))
        else {
            self.last_failure_reason = Some("receiver_scope_unavailable");
            return false;
        };
        let Some(receiver) = super::selected_team_leader_receiver(&resolved.state, team_key) else {
            self.last_failure_reason = Some("receiver_missing");
            return false;
        };
        let leader_transport = receiver
            .get("tmux_socket")
            .and_then(serde_json::Value::as_str)
            .filter(|endpoint| !endpoint.is_empty())
            .map(crate::transport_factory::leader_endpoint_transport);
        let live_channel_transport: &dyn Transport =
            leader_transport.as_deref().unwrap_or(self.transport);
        if !matches!(
            crate::messaging::resolve_live_leader_channel(
                workspace,
                receiver,
                live_channel_transport,
            ),
            crate::messaging::LeaderChannelResolution::Live(_)
        ) {
            self.last_failure_reason = Some("receiver_live_channel_unavailable");
            return false;
        }
        self.last_failure_reason = None;
        true
    }

    fn readback_failure_reason(&self) -> Option<&'static str> {
        self.last_failure_reason
    }

    fn frozen_seed_receipt(&self) -> Option<(serde_json::Value, serde_json::Value)> {
        self.frozen_owner.clone().zip(self.frozen_receiver.clone())
    }
}

const FRESH_BIND_REFUSAL_EVENT: &str = "quick_start.leader_bind_refused";

// The event log is already scoped to `workspace`; `team_key` keeps a
// multi-team log unambiguous without copying paths or caller details.
fn record_fresh_bind_refusal(
    workspace: &Path,
    team_key: &str,
    stage: &'static str,
    reason: &'static str,
) {
    LAST_FRESH_BIND_REFUSAL.with(|cell| {
        *cell.borrow_mut() = Some((stage, reason));
    });
    let _ = crate::event_log::EventLog::new(workspace).write(
        FRESH_BIND_REFUSAL_EVENT,
        serde_json::json!({
            "operation": "fresh_quick_start_leader_bind",
            "team_key": team_key,
            "stage": stage,
            "reason": reason,
        }),
    );
}

thread_local! {
    static LAST_FRESH_BIND_REFUSAL: std::cell::RefCell<Option<(&'static str, &'static str)>> =
        const { std::cell::RefCell::new(None) };
}

fn take_fresh_bind_refusal() -> Option<(&'static str, &'static str)> {
    LAST_FRESH_BIND_REFUSAL.with(|cell| cell.borrow_mut().take())
}

fn refuse_fresh_bind(
    workspace: &Path,
    team_key: &str,
    stage: &'static str,
    reason: &'static str,
) -> Result<bool, LifecycleError> {
    LAST_FRESH_BIND_REFUSAL.with(|cell| {
        *cell.borrow_mut() = Some((stage, reason));
    });
    record_fresh_bind_refusal(workspace, team_key, stage, reason);
    Ok(false)
}

struct BindingFileSnapshot {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

impl BindingFileSnapshot {
    fn capture(path: PathBuf) -> Self {
        let bytes = std::fs::read(&path).ok();
        Self { path, bytes }
    }
}

fn binding_snapshots(workspace: &Path, team_key: &str) -> Vec<BindingFileSnapshot> {
    let mut snapshots = vec![BindingFileSnapshot::capture(
        crate::state::persist::runtime_state_path(workspace),
    )];
    if let Some(dir) = crate::leader::registry::registry_dir() {
        snapshots.push(BindingFileSnapshot::capture(dir.join(format!(
            "{}__{team_key}.json",
            crate::leader::registry::workspace_hash(workspace)
        ))));
    }
    snapshots
}

fn same_workspace(left: &Path, right: &Path) -> bool {
    std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf())
        == std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf())
}

fn quick_start_tmux_endpoints_match(bound: &str, endpoint: &str) -> bool {
    if bound == endpoint {
        return true;
    }
    // A workspace transport uses a short `-L` name, while the native launcher
    // persists an absolute `-S` path. Compare full resolved paths, never basenames.
    let socket_path = |value: &str| {
        let path = if Path::new(value).is_absolute() {
            Some(PathBuf::from(value))
        } else {
            crate::tmux_backend::socket_path_for_name(value)
        };
        path.map(|path| crate::state::owner_gate::realpath_like(&path))
    };
    socket_path(bound)
        .zip(socket_path(endpoint))
        .is_some_and(|(bound, endpoint)| bound == endpoint)
}

fn persisted_binding_matches_verified_pane(
    state: &serde_json::Value,
    workspace: &Path,
    pane: &PaneId,
    provider: crate::provider::Provider,
    endpoint: Option<&str>,
) -> bool {
    let Some(endpoint) = endpoint.filter(|value| !value.is_empty()) else {
        return false;
    };
    if state
        .get("workspace")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .is_some_and(|value| !same_workspace(Path::new(value), workspace))
    {
        return false;
    }
    let Some(owner) = state
        .get("team_owner")
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    let Some(receiver) = state
        .get("leader_receiver")
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    let provider = serde_json::to_value(provider)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string));
    let Some(provider) = provider.as_deref() else {
        return false;
    };
    let owner_epoch = owner.get("owner_epoch").and_then(serde_json::Value::as_u64);
    let receiver_epoch = receiver
        .get("owner_epoch")
        .and_then(serde_json::Value::as_u64);
    let owner_uuid = owner
        .get("leader_session_uuid")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty());
    let receiver_uuid = receiver
        .get("leader_session_uuid")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty());
    receiver.get("status").and_then(serde_json::Value::as_str) == Some("attached")
        && receiver.get("mode").and_then(serde_json::Value::as_str) == Some("direct_tmux")
        && owner.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane.as_str())
        && receiver.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane.as_str())
        && owner.get("provider").and_then(serde_json::Value::as_str) == Some(provider)
        && receiver.get("provider").and_then(serde_json::Value::as_str) == Some(provider)
        && owner_epoch.is_some_and(|epoch| epoch > 0)
        && owner_epoch == receiver_epoch
        && owner_uuid.is_some()
        && owner_uuid == receiver_uuid
        && receiver
            .get("tmux_socket")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|bound| quick_start_tmux_endpoints_match(bound, endpoint))
        && receiver
            .get("authorized_team_workspace")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .is_none_or(|value| same_workspace(Path::new(value), workspace))
}

fn bind_fresh_quick_start_leader_with<O: FreshQuickStartLeaderBindingOps>(
    workspace: &Path,
    team_key: &str,
    seeded_owner: Option<&serde_json::Value>,
    ops: &mut O,
) -> Result<bool, LifecycleError> {
    let Ok(resolved) =
        crate::state::projection::resolve_runtime_team_scope(workspace, Some(team_key))
    else {
        return refuse_fresh_bind(workspace, team_key, "scope", "scope_unresolved");
    };
    if resolved.canonical_team_key != team_key {
        return refuse_fresh_bind(workspace, team_key, "scope", "scope_key_mismatch");
    }
    let mut state = resolved.state;
    let Some(pane) = ops.caller_pane().filter(|pane| !pane.is_empty()) else {
        return refuse_fresh_bind(workspace, team_key, "caller_pane", "caller_pane_missing");
    };
    let pane = PaneId::new(pane);
    let Some(command) = ops
        .observe_command(&pane)
        .filter(|command| !command.trim().is_empty())
    else {
        return refuse_fresh_bind(
            workspace,
            team_key,
            "command_observation",
            "command_unobservable",
        );
    };
    let provider = match ops.caller_resolution() {
        crate::layout::worker_env::CallerProviderResolution::Valid(provider) => provider,
        crate::layout::worker_env::CallerProviderResolution::Invalid => {
            return refuse_fresh_bind(
                workspace,
                team_key,
                "strict_provider",
                "invalid_caller_tuple",
            );
        }
        crate::layout::worker_env::CallerProviderResolution::Absent => {
            match crate::leader::owner_bind::strict_owner_bind_provider(
                ops.explicit_provider().as_deref(),
                &command,
            ) {
                Some(provider) => provider,
                None => {
                    return refuse_fresh_bind(
                        workspace,
                        team_key,
                        "strict_provider",
                        "provider_unresolved",
                    );
                }
            }
        }
    };
    let endpoint = ops.tmux_endpoint();
    let has_persisted_binding = ["team_owner", "leader_receiver"]
        .iter()
        .any(|key| state.get(*key).is_some_and(|value| !value.is_null()));
    // `claimed_via` is historical state, not proof that this invocation seeded
    // the owner. Cleanup is allowed only when the caller supplies the exact
    // in-memory seed created immediately before this bind attempt and the
    // projected state still contains that seed.
    let current_receiver = state.get("leader_receiver");
    let frozen_receipt = ops.frozen_seed_receipt();
    let fresh_seeded_binding =
        if let Some((frozen_owner, frozen_receiver)) = frozen_receipt.as_ref() {
            state
                .get("team_owner")
                .is_some_and(|current| current == frozen_owner)
                && current_receiver.is_some_and(|current| current == frozen_receiver)
        } else {
            let pending_seed_receiver = current_receiver.is_some_and(|receiver| {
                receiver.get("status").and_then(serde_json::Value::as_str) == Some("pending")
                    && receiver
                        .get("discovery")
                        .and_then(serde_json::Value::as_str)
                        == Some("quick_start_seed")
            });
            seeded_owner.is_some_and(|seed| {
                state
                    .get("team_owner")
                    .is_some_and(|current| current == seed)
                    && pending_seed_receiver
            })
        };
    let seeded_receiver = frozen_receipt
        .as_ref()
        .map(|(_, receiver)| receiver.clone())
        .or_else(|| {
            if fresh_seeded_binding {
                current_receiver.cloned()
            } else {
                None
            }
        });
    // Same-Team owner collision remains fail-closed. Cross-Team registry rows
    // are intentionally irrelevant: pane ids are scoped to their tmux server,
    // and independent endpoints may reuse the same numeric id.
    if has_persisted_binding
        && !fresh_seeded_binding
        && !persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &pane,
            provider,
            endpoint.as_deref(),
        )
    {
        return refuse_fresh_bind(
            workspace,
            team_key,
            "persisted_binding",
            "persisted_binding_mismatch",
        );
    }
    // Registry publication is the commit point. Restore persisted surfaces on
    // failure, except for the caller-seeded owner that must be cleared.
    let snapshots = binding_snapshots(workspace, team_key);
    let attached = if fresh_seeded_binding {
        ops.attach(workspace, &mut state, &pane, provider)
    } else {
        has_persisted_binding || ops.attach(workspace, &mut state, &pane, provider)
    };
    let cleanup_grant = ops.applied_grant().or_else(|| {
        seeded_owner
            .filter(|seed| {
                fresh_seeded_binding
                    && state
                        .get("team_owner")
                        .is_some_and(|current| current == *seed)
            })
            .zip(seeded_receiver.clone())
            .map(|(owner, receiver)| (owner.clone(), receiver))
    });
    let committed = if !attached {
        record_fresh_bind_refusal(
            workspace,
            team_key,
            "attach",
            ops.attach_failure_reason().unwrap_or("attach_failed"),
        );
        false
    } else if !ops.register(workspace, team_key) {
        record_fresh_bind_refusal(
            workspace,
            team_key,
            "registry_register",
            ops.register_failure_reason()
                .unwrap_or("registry_register_failed"),
        );
        false
    } else if !ops.canonical_readback(workspace, team_key) {
        record_fresh_bind_refusal(
            workspace,
            team_key,
            "registry_readback",
            ops.readback_failure_reason()
                .unwrap_or("registry_readback_failed"),
        );
        false
    } else {
        true
    };
    if !committed {
        if ops.attach_cas_conflict() {
            return Ok(false);
        }
        if fresh_seeded_binding {
            // The registry receipt is the exact bytes this writer published;
            // conditional restore compares and mutates under the registry
            // owner's lock, so a concurrent winner is never rolled back.
            let registry_rollback_error = ops
                .registry_receipt()
                .and_then(|receipt| restore_registry_receipt(&snapshots, &receipt).err());
            let state_rollback_error = if let Some((expected_owner, expected_receiver)) =
                cleanup_grant.as_ref()
            {
                clear_fresh_binding_on_refusal(
                    workspace,
                    &mut state,
                    team_key,
                    expected_owner,
                    Some((expected_owner, expected_receiver)),
                )
                .err()
            } else if let Some(seed) = seeded_owner.filter(|seed| {
                state
                    .get("team_owner")
                    .is_some_and(|current| current == *seed)
            }) {
                clear_fresh_binding_on_refusal(workspace, &mut state, team_key, seed, None).err()
            } else {
                restore_this_attempt_state(
                    workspace,
                    team_key,
                    snapshots.first(),
                    ops.applied_grant().as_ref(),
                    &ops.this_attempt_extra_state_keys(),
                )
                .err()
            };
            if let Some(error) =
                combine_rollback_errors(state_rollback_error, registry_rollback_error)
            {
                return Err(error);
            }
        } else {
            let registry_rollback_error = ops
                .registry_receipt()
                .and_then(|receipt| restore_registry_receipt(&snapshots, &receipt).err());
            let state_rollback_error = restore_this_attempt_state(
                workspace,
                team_key,
                snapshots.first(),
                ops.applied_grant().as_ref(),
                &ops.this_attempt_extra_state_keys(),
            )
            .err();
            if let Some(error) =
                combine_rollback_errors(state_rollback_error, registry_rollback_error)
            {
                return Err(error);
            }
        }
    }
    Ok(committed)
}

fn combine_rollback_errors(
    state: Option<LifecycleError>,
    registry: Option<LifecycleError>,
) -> Option<LifecycleError> {
    match (state, registry) {
        (None, None) => None,
        (Some(error), None) | (None, Some(error)) => Some(error),
        (Some(state), Some(registry)) => {
            Some(LifecycleError::StatePersist(format!("{state}; {registry}")))
        }
    }
}

fn restore_this_attempt_state(
    workspace: &Path,
    team_key: &str,
    snapshot: Option<&BindingFileSnapshot>,
    this_grant: Option<&(serde_json::Value, serde_json::Value)>,
    extra_keys: &[&str],
) -> Result<(), LifecycleError> {
    if this_grant.is_none() && extra_keys.is_empty() {
        return Ok(());
    }
    let mut current = match crate::state::persist::load_runtime_state(workspace) {
        Ok(state) => state,
        Err(error) => {
            return Err(LifecycleError::StatePersist(format!(
                "quick-start binding cleanup failed: {error}"
            )));
        }
    };
    strip_this_attempt_extra_keys(&mut current, extra_keys);
    let Some((expected_owner, expected_receiver)) = this_grant else {
        return crate::state::repository::StateRepository::new(workspace)
            .save(
                crate::state::repository::StateWriteIntent::QuickStartBindingCleanup,
                &current,
            )
            .map_err(|error| {
                LifecycleError::StatePersist(format!("quick-start binding cleanup failed: {error}"))
            });
    };
    let previous = match snapshot.map(|snapshot| snapshot.bytes.as_deref()) {
        Some(Some(bytes)) => {
            serde_json::from_slice::<serde_json::Value>(bytes).map_err(|error| {
                LifecycleError::StatePersist(format!("quick-start binding cleanup failed: {error}"))
            })?
        }
        Some(None) | None => serde_json::Value::Null,
    };
    let previous_owner = previous
        .pointer(&format!("/teams/{team_key}/team_owner"))
        .cloned()
        .or_else(|| previous.get("team_owner").cloned())
        .unwrap_or(serde_json::Value::Null);
    let previous_receiver = previous
        .pointer(&format!("/teams/{team_key}/leader_receiver"))
        .cloned()
        .or_else(|| previous.get("leader_receiver").cloned())
        .unwrap_or(serde_json::Value::Null);
    let no_previous_binding = previous_owner.is_null() && previous_receiver.is_null();
    if no_previous_binding {
        if let Some(team) = current
            .get_mut("teams")
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|teams| teams.get_mut(team_key))
            .and_then(serde_json::Value::as_object_mut)
        {
            team.insert("team_owner".to_string(), serde_json::Value::Null);
            team.insert("leader_receiver".to_string(), serde_json::Value::Null);
        }
        return crate::state::repository::StateRepository::new(workspace)
            .save(
                crate::state::repository::StateWriteIntent::ClearExactTeamOwnerAndReceiver {
                    team_key,
                    seed: expected_owner,
                    expected_receiver,
                },
                &current,
            )
            .map_err(|error| {
                LifecycleError::StatePersist(format!("quick-start binding cleanup failed: {error}"))
            });
    }
    crate::state::repository::StateRepository::new(workspace)
        .save(
            crate::state::repository::StateWriteIntent::RestoreExactTeamOwnerAndReceiver {
                team_key,
                expected_owner,
                expected_receiver,
                previous_owner: &previous_owner,
                previous_receiver: &previous_receiver,
            },
            &current,
        )
        .map_err(|error| {
            LifecycleError::StatePersist(format!("quick-start binding cleanup failed: {error}"))
        })
}

fn strip_this_attempt_extra_keys(state: &mut serde_json::Value, extra_keys: &[&str]) {
    if let Some(root) = state.as_object_mut() {
        for key in extra_keys {
            root.remove(*key);
        }
    }
}

fn restore_registry_receipt(
    snapshots: &[BindingFileSnapshot],
    receipt: &crate::leader::registry::RegistryWriteReceipt,
) -> Result<(), LifecycleError> {
    let previous = snapshots
        .iter()
        .find(|snapshot| snapshot.path == receipt.path)
        .and_then(|snapshot| snapshot.bytes.as_deref());
    match crate::leader::registry::restore_entry_if_current_matches(receipt, previous) {
        Ok(crate::leader::registry::RegistryRollback::Restored)
        | Ok(crate::leader::registry::RegistryRollback::Superseded) => Ok(()),
        Err(error) => Err(LifecycleError::StatePersist(format!(
            "quick-start registry rollback failed: {error}"
        ))),
    }
}

fn should_emit_workspace_socket_missing_hint(
    selected_source: Option<&str>,
    workspace_socket_missing: bool,
) -> bool {
    workspace_socket_missing && selected_source != Some("leader_env")
}

fn clear_fresh_binding_on_refusal(
    workspace: &Path,
    state: &mut serde_json::Value,
    team_key: &str,
    seed: &serde_json::Value,
    expected_grant: Option<(&serde_json::Value, &serde_json::Value)>,
) -> Result<(), LifecycleError> {
    // Tombstone only this attempt's exact grant. The lock-held persist merge
    // compares the on-disk owner and applied receiver; a concurrent owner or
    // receiver update is copied back and the epoch is not bumped.
    if let Some(obj) = state.as_object_mut() {
        obj.remove("leader_receiver");
        obj.remove("team_owner");
        obj.remove("owner_epoch");
    }
    if let Some(team) = state
        .get_mut("teams")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|teams| teams.get_mut(team_key))
        .and_then(serde_json::Value::as_object_mut)
    {
        team.insert("leader_receiver".to_string(), serde_json::Value::Null);
        team.insert("team_owner".to_string(), serde_json::Value::Null);
    }
    let intent = if let Some((expected_owner, expected_receiver)) = expected_grant {
        crate::state::repository::StateWriteIntent::ClearExactTeamOwnerAndReceiver {
            team_key,
            seed: expected_owner,
            expected_receiver,
        }
    } else {
        crate::state::repository::StateWriteIntent::ClearExactTeamOwner { team_key, seed }
    };
    crate::state::repository::StateRepository::new(workspace)
        .save(intent, state)
        .map_err(|error| {
            LifecycleError::StatePersist(format!("quick-start binding cleanup failed: {error}"))
        })
}

fn existing_runtime_identity_view(
    state: &serde_json::Value,
    requested_team: Option<&str>,
) -> serde_json::Value {
    let Some(team) = requested_team.filter(|team| !team.is_empty()) else {
        return state.clone();
    };
    let teams = state.get("teams").and_then(serde_json::Value::as_object);
    if teams.is_some_and(|teams| teams.contains_key(team) || !teams.is_empty()) {
        return crate::state::projection::project_top_level_view(state, team);
    }
    state.clone()
}

fn caller_read_transport() -> Option<Box<dyn Transport>> {
    let endpoint = crate::tmux_backend::socket_name_from_tmux_env()?;
    // Unit tests use an injected transport even when they seed a synthetic TMUX
    // tuple.  Never make those hermetic tests depend on a host tmux server; the
    // production path below remains a read-only endpoint probe.
    #[cfg(test)]
    if !Path::new(&endpoint).exists() {
        return None;
    }
    Some(Box::new(
        crate::tmux_backend::TmuxBackend::for_tmux_endpoint(&endpoint),
    ))
}

fn caller_tmux_endpoint(transport: &dyn Transport) -> Option<String> {
    // Admission, seeding and binding must validate the server we actually use
    // to observe the caller, not the independently selected worker server.
    let caller_transport = caller_read_transport();
    caller_transport.as_deref().unwrap_or(transport).tmux_endpoint()
}

fn query_caller_pane_command(transport: &dyn Transport, pane: &PaneId) -> Option<String> {
    let caller_transport = caller_read_transport();
    let query_transport: &dyn Transport = caller_transport.as_deref().unwrap_or(transport);
    query_transport
        .query(&Target::Pane(pane.clone()), PaneField::PaneCurrentCommand)
        .ok()
        .flatten()
        .filter(|command| !command.trim().is_empty())
}

fn list_caller_targets(
    transport: &dyn Transport,
) -> Result<Vec<crate::transport::PaneInfo>, crate::transport::TransportError> {
    if let Some(caller_transport) = caller_read_transport() {
        caller_transport.list_targets()
    } else {
        transport.list_targets()
    }
}

fn preflight_fresh_leader_identity(
    transport: &dyn Transport,
) -> Option<(String, Vec<String>, Vec<String>)> {
    let pane = std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane| !pane.is_empty());
    let current_endpoint = crate::tmux_backend::socket_name_from_tmux_env();
    let refusal = |stage: &str, reason: &str, action: &str| {
        Some((
            format!("quick-start refused before spawn: {}", reason.replace('_', " ")),
            vec![format!("stage={stage} reason={reason}")],
            vec![action.to_string()],
        ))
    };
    let resolution = crate::layout::worker_env::caller_provider_resolution(
        pane.as_deref(),
        current_endpoint.as_deref(),
        caller_tmux_endpoint(transport).as_deref(),
    );
    if matches!(resolution, crate::layout::worker_env::CallerProviderResolution::Invalid) {
        let detail = crate::layout::worker_env::invalid_caller_tuple_message(
            pane.as_deref(),
            current_endpoint.as_deref(),
            caller_tmux_endpoint(transport).as_deref(),
        );
        return Some((
            format!("quick-start refused before spawn: {detail}"),
            vec![format!("stage=strict_provider reason=invalid_caller_tuple; {detail}")],
            vec![crate::layout::worker_env::CALLER_CONTEXT_RECOVERY.into()],
        ));
    }
    let Some(pane) = pane else {
        return refusal("caller_pane", "caller_pane_missing",
            "run start from the intended live Leader provider pane; no workers or coordinator were started");
    };
    let pane = PaneId::new(pane);
    let command = query_caller_pane_command(transport, &pane).unwrap_or_default();
    if command.trim().is_empty() {
        if std::process::Command::new("tmux").arg("-V").output()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return refusal("command_observation", "tmux_unavailable",
                "install tmux or restore tmux on PATH, then retry from this Leader pane");
        }
        return refusal("command_observation", "command_unobservable",
            "run from a live provider pane; do not run claim-leader");
    }
    if matches!(resolution, crate::layout::worker_env::CallerProviderResolution::Absent) {
        let explicit = std::env::var("TEAM_AGENT_LEADER_PROVIDER")
            .ok().filter(|provider| !provider.is_empty());
        if crate::leader::owner_bind::strict_owner_bind_provider(explicit.as_deref(), &command).is_none() {
            return refusal("strict_provider", "provider_unresolved",
                "TEAM_AGENT_LEADER_PROVIDER names no known provider; unset it or set a known provider, then retry; do not run claim-leader");
        }
    }
    // A typed caller tuple is identity evidence, not proof that its pane still
    // exists. Use the caller's endpoint, never the worker server's same %id.
    let targets = match list_caller_targets(transport) {
        Ok(targets) => targets,
        Err(_) => return refusal("caller_pane", "caller_pane_unobservable",
            "inspect the intended Leader endpoint; no workers or coordinator were started"),
    };
    let Some(target) = targets.iter().find(|target| target.pane_id == pane) else {
        return refusal("caller_pane", "caller_pane_not_live",
            "run from the intended live Leader pane; no workers or coordinator were started");
    };
    if target.current_path.as_ref().is_none_or(|path| path.as_os_str().is_empty()) {
        return refusal("caller_pane", "caller_cwd_unobservable",
            "inspect the intended Leader pane workspace before retrying start");
    }
    None
}

fn bind_fresh_quick_start_leader(
    workspace: &Path,
    team_key: &str,
    seeded_owner: Option<&serde_json::Value>,
    seeded_receiver: Option<&serde_json::Value>,
    transport: &dyn Transport,
) -> Result<bool, LifecycleError> {
    bind_fresh_quick_start_leader_with(
        workspace,
        team_key,
        seeded_owner,
        &mut RuntimeFreshQuickStartLeaderBindingOps {
            transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: seeded_owner.cloned(),
            frozen_receiver: seeded_receiver.cloned(),
            nonce_writer: None,
        },
    )
}

/// ---
/// purpose: 由角色目录推出 workspace 后一键起队
/// params:
///   agents_dir: 角色定义目录
///   name: 请求的团队名
///   yes: 免确认标志
///   team_id: 显式团队键，优先于 name
/// returns: 起队报告
/// errors: 透传实体实现的错误
/// contract_id: lifecycle.quick_start.entry
/// ---
/// `quick_start(agents_dir, name, yes, team_id)`(`diagnose/quick_start.py:18`)。
/// 面向用户的零配置入口:编译 team_dir → `launch` → autobind leader receiver → 起
/// coordinator → `wait_ready` 轮询就绪。归入 lifecycle module(不与 diagnose 混)。
#[cfg(test)]
pub fn quick_start(
    agents_dir: &Path,
    name: Option<&str>,
    yes: bool,
    team_id: Option<&str>,
) -> Result<QuickStartReport, LifecycleError> {
    let workspace = team_workspace(agents_dir);
    quick_start_in_workspace(&workspace, agents_dir, name, yes, team_id)
}

/// ---
/// purpose: 在指定 workspace 起队，transport 优先复用调用方所在 tmux socket
/// returns: 起队报告
/// errors: 透传实体实现的错误
/// contract_id: lifecycle.quick_start.entry
/// ---
#[cfg(test)]
pub(crate) fn quick_start_in_workspace(
    workspace: &Path,
    agents_dir: &Path,
    name: Option<&str>,
    yes: bool,
    team_id: Option<&str>,
) -> Result<QuickStartReport, LifecycleError> {
    let workspace = explicit_quick_start_workspace(workspace);
    let transport = quick_start_tmux_backend(&workspace);
    quick_start_with_transport_in_workspace(&workspace, agents_dir, name, yes, team_id, &transport)
}

/// ---
/// purpose: 带后端字面量的起队入口
/// params:
///   backend: 未给或为 tmux 时走既有 tmux 路径，其余字面量经 transport 工厂解析
/// returns: 起队报告
/// errors: 后端字面量不认识时返回 TeamSelect；工厂拒绝或后端不可用时如实报错，不退回 tmux
/// ---
/// 0.5.x Phase 1d Batch 2: quick-start with an optional
/// `--backend <tmux|conpty>` override. When `backend` is `None` or
/// `Some("tmux")` the transport is the same one the legacy entrypoint
/// built (byte-equivalent to Phase 1c), so tmux users see no
/// behavioral change.
///
/// When `backend` is `Some("conpty")`, this call routes through the
/// factory. On a host without a live shim client (i.e. every
/// non-Windows host today), the resulting `ConPtyBackend` degrades
/// its spawn/inject/capture calls to `TransportError::MuxUnavailable`
/// honestly — MUST-NOT-13 + CR C-1 ①. Users see a real "conpty
/// unavailable" error rather than a silent tmux fallback.
pub fn quick_start_in_workspace_with_backend(
    workspace: &Path,
    agents_dir: &Path,
    name: Option<&str>,
    yes: bool,
    team_id: Option<&str>,
    backend: Option<&str>,
) -> Result<QuickStartReport, LifecycleError> {
    validate_requested_team_key(team_id.or(name))?;
    let workspace = explicit_quick_start_workspace(workspace);
    // Default / `tmux` literal: preserve the existing tmux path
    // BYTE-FOR-BYTE. This is the CR §Batch 2 Verification anchor:
    // `quick-start` without `--backend` produces byte-equivalent tmux
    // behavior.
    let literal = backend.map(str::trim);
    let is_tmux_or_default = matches!(literal, None | Some("") | Some("tmux") | Some("TMUX"));
    if is_tmux_or_default {
        let transport = quick_start_tmux_backend(&workspace);
        return quick_start_with_transport_in_workspace(
            &workspace, agents_dir, name, yes, team_id, &transport,
        );
    }
    // Explicit non-tmux backend: route through the factory. Parse the
    // literal, then delegate. On unsupported literals or refused
    // preconditions we return `LifecycleError` — never silently pick
    // tmux (CR C-1 ①/②).
    let requested = crate::transport_factory::RequestedTransportBackend::parse_literal(
        literal.unwrap_or_default(),
    )
    .ok_or_else(|| {
        LifecycleError::TeamSelect(format!(
            "unsupported --backend literal {literal:?}; expected `tmux` or `conpty` \
             (Phase 1d does not auto-map `pty` to conpty — CR C-1 ②)"
        ))
    })?;
    let team_key_for_factory = team_id;
    // The PTY host is a native transport obligation, not a coordination base.
    // Its verified handshake publishes readiness; detach preserves the host
    // after this one-shot CLI exits, without an unrelated timer process.
    #[cfg(windows)]
    if matches!(requested, crate::transport_factory::RequestedTransportBackend::ConPty) {
        let team_key_str = team_key_for_factory.ok_or_else(|| {
            LifecycleError::TeamSelect("team_key required for --backend conpty on Windows".into())
        })?;
        let caller_transport = quick_start_tmux_backend(&workspace);
        if let Some((summary, blockers, next_actions)) = preflight_fresh_leader_identity(&caller_transport) {
            return Ok(QuickStartReport::PreflightBlocked {
                summary, blockers, next_actions, attach_commands: Vec::new(),
            });
        }
        let workspace_hash = crate::tmux_backend::workspace_short_hash_pub(&workspace);
        crate::coordinator::conpty_shim::ensure_shim_running(&workspace, team_key_str, &workspace_hash)
            .map_err(|error| LifecycleError::TeamSelect(format!("PTY host unavailable: {error}")))?
            .detach();
    }
    let input = crate::transport_factory::TransportFactoryInput::new(
        &workspace,
        crate::transport_factory::TransportPurpose::Launch,
    )
    .with_team_key(team_key_for_factory)
    .with_explicit_backend(Some(requested));
    // On Windows the factory needs to SEE the freshly-persisted
    // `state.transport.shim.pipe_ready = true` marker so its
    // `conpty_pipe_ready` gate opens.
    #[cfg(windows)]
    let state_value = crate::state::repository::StateRepository::new(&workspace)
        .load_workspace_if_exists_without_migrations()
        .ok()
        .flatten();
    #[cfg(windows)]
    let input = match state_value.as_ref() {
        Some(v) => input.with_state(Some(v)),
        None => input,
    };
    let resolved = crate::transport_factory::resolve_transport(input)
        .map_err(|e| LifecycleError::TeamSelect(e.to_string()))?;
    // Hand the boxed backend down as `&dyn Transport`.
    quick_start_with_transport_in_workspace(
        &workspace,
        agents_dir,
        name,
        yes,
        team_id,
        &*resolved.backend,
    )
}

/// ---
/// purpose: 带注入 transport 的起队入口，由角色目录推 workspace
/// returns: 起队报告
/// errors: 透传实体实现的错误
/// contract_id: lifecycle.quick_start.entry
/// ---
#[cfg(test)]
pub(crate) fn quick_start_with_transport(
    agents_dir: &Path,
    name: Option<&str>,
    yes: bool,
    team_id: Option<&str>,
    transport: &dyn Transport,
) -> Result<QuickStartReport, LifecycleError> {
    let workspace = team_workspace(agents_dir);
    quick_start_with_transport_in_workspace(&workspace, agents_dir, name, yes, team_id, transport)
}

/// ---
/// purpose: 起队的实体实现，校验 leader pane、编译 spec、定团队键、判层级、必要时早退，然后起队并给 attach 指引
/// returns: 起队报告，含 session 名与 attach 命令
/// errors: leader pane 环境无效返回 RequirementUnmet；角色目录不存在或编译失败返回 Compile；嵌套层级超限返回 RequirementUnmet；读 state 失败返回 StatePersist
/// ---
pub(crate) fn quick_start_with_transport_in_workspace(
    workspace: &Path,
    agents_dir: &Path,
    name: Option<&str>,
    yes: bool,
    team_id: Option<&str>,
    transport: &dyn Transport,
) -> Result<QuickStartReport, LifecycleError> {
    let mut discover = |requested: &str| {
        crate::lifecycle::launch::pi_mcp::pi_model_candidates(requested).map_err(|_| ())
    };
    quick_start_with_transport_in_workspace_pi_preflight(
        workspace,
        agents_dir,
        name,
        yes,
        team_id,
        transport,
        &mut discover,
    )
}

pub(crate) fn quick_start_with_transport_in_workspace_pi_preflight(
    workspace: &Path,
    agents_dir: &Path,
    name: Option<&str>,
    yes: bool,
    team_id: Option<&str>,
    transport: &dyn Transport,
    discover: &mut dyn FnMut(&str) -> Result<Vec<String>, ()>,
) -> Result<QuickStartReport, LifecycleError> {
    validate_requested_team_key(team_id.or(name))?;
    // B-7 / 036b N38 三行 fail-fast — TEAM_AGENT_LEADER_PANE_ID 主动路径在 quick-start
    // 入口验活;死/缺(Dead)的 pane 必须明确报错,不可 silent bind 到 spawner /
    // owner_bind / lease / display 任一消费点。被动路径(display/seed 等)各自走
    // 降级+event,不在这里挡。错误三行式:error(含 pane id 字面)/action(unset
    // 或修 env)/log(env var 名)。
    let team_workspace = team_workspace(agents_dir);
    let warning_workspaces = [workspace, team_workspace.as_path()];
    validate_active_leader_pane_env_with_workspaces(transport, &warning_workspaces)?;
    if !agents_dir.exists() {
        return Err(LifecycleError::Compile(format!(
            "agents dir not found: {}",
            agents_dir.display()
        )));
    }
    crate::lifecycle::launch::run_pi_catalog_preflight(agents_dir, discover)?;
    let mut fresh_contract_root = None;
    #[cfg(unix)]
    {
        let input = crate::cli::QuickStartArgs {
            workspace: workspace.into(),
            agents_dir: agents_dir.into(),
            name: name.map(str::to_owned),
            team_id: team_id.map(str::to_owned),
            yes: false,
            json: false,
            detail: false,
            backend: Some(
                if matches!(transport.kind(), crate::transport::BackendKind::Tmux) {
                    "tmux"
                } else {
                    "conpty"
                }
                .into(),
            ),
        };
        if let Some(config) = crate::contract_runtime::config::read_team(&input)
            .map_err(|error| LifecycleError::Compile(error.to_string()))?
        {
            crate::contract_runtime::backend::preflight(&config)
                .map_err(|error| LifecycleError::Provider(error.to_string()))?;
            let root = crate::contract_runtime::backend::root_for(workspace, &config.scope);
            if !root.exists() { fresh_contract_root = Some(root); }
        }
    }
    let workspace = workspace.to_path_buf();
    let mut spec = crate::compiler::compile_team(agents_dir)
        .map_err(|e| LifecycleError::Compile(e.to_string()))?;
    override_spec_workspace(&mut spec, &workspace);
    let explicit_team_key = quick_start_requested_team_key(team_id, name).map(str::to_string);
    let canonical_team_key = explicit_team_key
        .clone()
        .or_else(|| spec_team_id(&spec).filter(|team| !team.is_empty()))
        .unwrap_or_else(|| {
            runtime_team_key_for_spec(
                &agents_dir.join("team.spec.yaml"),
                &spec,
                &spec_session_name(&spec),
            )
        });
    let requested_team = Some(canonical_team_key.clone());
    let team_depth = quick_start_depth_guard(
        &workspace,
        agents_dir,
        requested_team.as_deref(),
        matches!(transport.kind(), crate::transport::BackendKind::Tmux),
    )?;
    let state_path = crate::state::persist::runtime_state_path(&workspace);
    let mut leader_bootstrap = None;
    if state_path.exists() {
        let state = crate::state::persist::load_runtime_state_without_migrations(&workspace)
            .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
        if requested_team
            .as_deref()
            .is_none_or(|team| runtime_state_has_quick_start_team(&state, team))
        {
            let identity = existing_runtime_identity_view(&state, requested_team.as_deref());
            let session_name = identity
                .get("session_name")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(SessionName::new);
            let attach_commands = session_name
                .as_ref()
                .map(|session| {
                    let windows = quick_start_attach_window_names(&identity);
                    attach_commands_for_runtime_windows(
                        identity
                            .get("tmux_endpoint")
                            .and_then(serde_json::Value::as_str)
                            .or_else(|| {
                                identity
                                    .get("tmux_socket")
                                    .and_then(serde_json::Value::as_str)
                            })
                            .or_else(|| {
                                state
                                    .get("tmux_endpoint")
                                    .and_then(serde_json::Value::as_str)
                            })
                            .or_else(|| {
                                state.get("tmux_socket").and_then(serde_json::Value::as_str)
                            }),
                        &workspace,
                        session,
                        windows.iter().map(String::as_str),
                    )
                })
                .unwrap_or_default();
            // Stage QR (design doc .team/artifacts/quickstart-restart-separation-design.md):
            // quick-start is initial-creation-only. When the team
            // already has runtime state, do NOT mention `--fresh`
            // (it's been removed); steer the operator to the
            // restart flow which owns resume + reset semantics.
            let mut next_actions = vec![
                "this team already has runtime state — use `team-agent restart` \
                 to resume it (quick-start is for first-time creation only). \
                 If recovery is impossible and the operator EXPLICITLY \
                 accepts losing context, restart accepts `--allow-fresh`."
                    .to_string(),
            ];
            if session_name.is_some() {
                if should_emit_workspace_socket_missing_hint(
                    state
                        .get("tmux_socket_source")
                        .and_then(serde_json::Value::as_str),
                    crate::tmux_backend::socket_probe_missing_for_workspace(&workspace),
                ) {
                    next_actions.push(crate::tmux_backend::socket_missing_hint_for_workspace(
                        &workspace,
                    ));
                }
                next_actions.extend(attach_commands.iter().cloned());
            }
            let agent_ids = identity
                .get("agents")
                .and_then(serde_json::Value::as_object)
                .map(|agents| agents.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            return Ok(QuickStartReport::ExistingRuntime {
                team: requested_team.clone(),
                session_name,
                state_path: Some(state_path),
                next_actions,
                attach_commands,
                agent_ids,
            });
        }
        let entry = state
            .get("teams")
            .and_then(serde_json::Value::as_object)
            .and_then(|teams| teams.get(&canonical_team_key))
            .or_else(|| (crate::state::projection::team_state_key(&state) == canonical_team_key).then_some(&state));
        if let Some(entry) = entry.filter(|entry| is_quick_start_leader_bootstrap(entry)) {
            let mut bootstrap = entry.clone();
            bootstrap["team_key"] = serde_json::json!(canonical_team_key);
            leader_bootstrap = Some(bootstrap);
        }
    }
    // CR-040/042: repeated quick-start from one template with distinct --team-id/--name
    // must NOT collide on the template-derived tmux session. Override the compiled
    // spec's runtime.session_name with one derived from the REQUESTED team identity
    // so launch_with_transport (which reads runtime.session_name) spawns into an
    // isolated session per requested team.
    if let Some(requested) = explicit_team_key.as_deref() {
        override_spec_session_name(&mut spec, &crate::compiler::default_session_name(workspace.as_path(), requested));
    }
    let session_name = spec_session_name(&spec);
    // team_key 已在入口由显式 id/name 或 compiled spec identity 单次确定。
    let state_team_key = canonical_team_key;
    warn_ignored_owner_team_id(workspace.as_path(), agents_dir, &state_team_key);
    if let Some((summary, blockers, next_actions)) = preflight_fresh_leader_identity(transport) {
        return Ok(QuickStartReport::PreflightBlocked {
            summary,
            blockers,
            next_actions,
            attach_commands: Vec::new(),
        });
    }
    if let Some(bootstrap) = &leader_bootstrap {
        // Allow initialization, not takeover of the existing leader binding.
        ensure_owner_allowed_for_state(bootstrap, None)?;
    }
    // E5 spec 迁移:spec 写到 .team/runtime/<team_key>/(中间产物,绝不落用户目录 agents_dir)。
    // Bug2:原子写(tmp+rename),避免半截 spec。
    if transport_has_session(transport, &session_name) {
        return Err(LifecycleError::SessionConflict(format!(
            "tmux session already exists: {}", session_name.as_str()
        )));
    }
    for agent in spec_agent_values(&spec) {
        if agent.get("profile").is_some() {
            crate::lifecycle::profile_launch::preflight_role_profile(
                &workspace, agent, &agents_dir.join("profiles"),
            )?;
        }
    }

    let spec_path = crate::model::paths::runtime_spec_path(&workspace, &state_team_key);
    let attempt = super::attempt::NewTeamAttempt::capture(&workspace, &state_team_key, &spec, &spec_path, fresh_contract_root)?;
    let spec_write = write_spec_atomic(&spec_path, &spec);
    let resolved_spec_path =
        std::fs::canonicalize(&spec_path).unwrap_or_else(|_| spec_path.clone());
    let scoped_endpoint = caller_tmux_endpoint(transport);
    let mut state = initial_runtime_state(
        &spec,
        &resolved_spec_path,
        &workspace,
        agents_dir,
        &state_team_key,
        scoped_endpoint.as_deref(),
    );
    if let Some(bootstrap) = &leader_bootstrap {
        preserve_quick_start_bootstrap_binding(&mut state, bootstrap, &state_team_key);
    }
    // Keep this attempt-local seed separate from persisted `claimed_via`;
    // historical quick-start rows are never sufficient cleanup authority.
    let seeded_owner = state
        .get("teams")
        .and_then(serde_json::Value::as_object)
        .and_then(|teams| teams.get(&state_team_key))
        .and_then(|team| team.get("team_owner"))
        .filter(|owner| {
            owner.get("claimed_via").and_then(serde_json::Value::as_str) == Some("quick-start")
        })
        .cloned();
    let seeded_receiver = state
        .get("teams")
        .and_then(serde_json::Value::as_object)
        .and_then(|teams| teams.get(&state_team_key))
        .and_then(|team| team.get("leader_receiver"))
        .cloned()
        .or_else(|| state.get("leader_receiver").cloned());
    // 0.5.x Phase 1d hot-path 接线(裁决1 msg_76e1d98202b8): use the
    // generic annotator that writes `state.transport = { kind, source }`
    // for every backend AND (for tmux) preserves the existing
    // `tmux_endpoint`/`tmux_socket`/`tmux_socket_source` fields via the
    // inner `annotate_runtime_tmux_endpoint` call. Source is threaded
    // from the caller-side factory selection when available; the
    // legacy quick-start entrypoint currently passes `None` (defaults
    // to "unknown" in the payload) — Phase 2 refactor will thread
    // ResolvedTransport.source through the launch signature.
    annotate_runtime_transport(&mut state, transport, &workspace, None);
    // Native seats need an addressable seed during launch. It is provisional
    // until every spawn and its session ownership check succeeds.
    let launch_result = spec_write.and_then(|()| save_launched_team_state_for_key(
        &workspace, &state, Some(&state_team_key), None,
    ));
    // FIX (rt-host-a real-machine finding): dry_run=false so launch_with_transport calls spawn_agents
    // and really creates the tmux session + worker windows (was hardcoded true → never spawned, which
    // also starved the coordinator: no session → first tick TmuxSessionMissing → run_daemon loop exits).
    // 0.5.38 (`.team/artifacts/startup-latency-locate.md` §5): quick-start
    // owns the outer `launch.phase` timer so `coordinator_start` /
    // `readiness_wait` / `completed` fire monotonically after the inner
    // launch_with_transport's own `compile_spec` / `spawn_all` events.
    let quick_start_phase_timer = crate::lifecycle::restart::RestartPhaseTimer::start();
    let mut launch = match launch_result.and_then(|()| {
        attempt.execute_attempt(&workspace, &spec_path, transport)
    }) {
        Ok(report) => report,
        Err(error) => {
            attempt.rollback(&workspace, &state_team_key, &session_name, transport)
                .map_err(|rollback| LifecycleError::StatePersist(format!("{error}; rollback: {rollback}")))?;
            return Err(error);
        }
    };
    let coordinator_state = "not_required";
    let completion = (|| -> Result<(), LifecycleError> {
        annotate_persisted_team_depth(
            &workspace, &state_team_key,
            team_depth.parent_team_key.as_deref(), team_depth.team_depth,
        )?;
        // Recheck at the original bind/commit point: preflight is not a lease
        // over the caller pane. A lost caller must not start a coordinator.
        let _ = take_fresh_bind_refusal();
        launch.leader_receiver_attached = bind_fresh_quick_start_leader(
            &workspace, &state_team_key, seeded_owner.as_ref(),
            seeded_receiver.as_ref(), transport,
        )?;
        if !launch.leader_receiver_attached {
            if let Some((stage, reason)) = take_fresh_bind_refusal() {
                launch.leader_bind_stage = Some(stage.to_string());
                launch.leader_bind_reason = Some(reason.to_string());
            }
            return Err(LifecycleError::RequirementUnmet(format!(
                "Leader binding failed after worker launch: {}",
                launch.leader_bind_reason.as_deref().unwrap_or("unknown")
            )));
        }
        launch.session_capture_incomplete_agents =
            quick_start_session_capture_incomplete_agents(&workspace, &state_team_key);
        Ok(())
    })();
    if let Err(error) = completion {
        return Ok(QuickStartReport::Partial {
            workspace, session_name, launch: Box::new(launch), team: state_team_key,
            error: error.to_string(), coordinator_state: coordinator_state.to_string(),
        });
    }
    // BUG-7: build an honest readiness verdict from the post-spawn runtime state.
    // - If persist_spawn_agent_state (BUG-2 fix) marked any agent non-running, the
    //   team is observably Degraded.
    // - Otherwise the framework cannot itself verify that the worker's MCP tool set
    //   loaded successfully (provider-side codex/claude schema rejections happen
    //   asynchronously after spawn), so the verdict is PendingToolLoad — never
    //   bare Ready.
    quick_start_phase_timer.emit(
        &workspace,
        "launch.phase",
        crate::lifecycle::restart::LifecyclePhase::ReadinessWait,
    );
    let worker_readiness = quick_start_worker_readiness(&workspace, &state_team_key);
    // The selected server is the display surface. Do not invent a leader
    // window or omit native windows merely because they are not legacy starts.
    let attach_windows = transport.list_windows(&session_name).unwrap_or_default()
        .into_iter().map(|window| window.as_str().to_owned()).collect::<Vec<_>>();
    let attach_commands = attach_commands_for_runtime_windows(
        launch.tmux_endpoint.as_deref(),
        &workspace,
        &session_name,
        attach_windows.iter().map(String::as_str),
    );
    let mut next_actions = Vec::new();
    next_actions.push(
        "team initialized; use `team-agent start` for idempotent activation, or \
         `team-agent team restart` for an intentional restart; quick-start is a compatibility creation command"
            .to_string(),
    );
    if should_emit_workspace_socket_missing_hint(
        selected_tmux_socket_source(transport, &workspace),
        crate::tmux_backend::socket_probe_missing_for_workspace(&workspace),
    ) {
        next_actions.push(crate::tmux_backend::socket_missing_hint_for_workspace(
            &workspace,
        ));
    }
    next_actions.extend(attach_commands.iter().cloned());
    quick_start_phase_timer.emit(
        &workspace,
        "launch.phase",
        crate::lifecycle::restart::LifecyclePhase::Completed,
    );
    Ok(QuickStartReport::Ready {
        session_name,
        launch: Box::new(launch),
        next_actions,
        attach_commands,
        worker_readiness,
        team: state_team_key,
    })
}

fn validate_requested_team_key(key: Option<&str>) -> Result<(), LifecycleError> {
    if let Some(key) = key {
        if crate::model::paths::encode_scope_component(key).is_err()
            || Path::new(key).file_name() != Some(std::ffi::OsStr::new(key))
        {
            return Err(LifecycleError::TeamSelect("invalid team key: expected one path component".into()));
        }
    }
    Ok(())
}

fn preserve_quick_start_bootstrap_binding(
    state: &mut serde_json::Value,
    bootstrap: &serde_json::Value,
    team_key: &str,
) {
    let mut binding = crate::state::ownership::OwnershipWrite::new();
    if let Some(owner) = bootstrap.get("team_owner") {
        binding = binding.with_team_owner(owner.clone());
    }
    if let Some(receiver) = bootstrap.get("leader_receiver") {
        binding = binding.with_leader_receiver(receiver.clone());
    }
    if let Some(epoch) = bootstrap
        .get("owner_epoch")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            bootstrap
                .get("team_owner")
                .and_then(|owner| owner.get("owner_epoch"))
                .and_then(serde_json::Value::as_u64)
        })
    {
        binding = binding.with_owner_epoch(epoch);
    }
    crate::state::ownership::write_owner(state, team_key, binding);
    // This is the new launch's transient view, not the persisted bootstrap.
    // The canonical writer intentionally leaves root fields alone; remove the
    // provisional epoch-1 seed so save_launched_team_state cannot merge it back
    // over the preserved canonical binding. Reuse its existing view promotion.
    if let Some(root) = state.as_object_mut() {
        for key in ["team_owner", "leader_receiver", "owner_epoch"] {
            root.remove(key);
        }
    }
    super::state_projection::promote_launched_binding_from_team_entry(state, team_key);
    for key in ["leader_client", "is_external_leader"] {
        if let Some(value) = bootstrap.get(key) {
            state[key] = value.clone();
        }
    }
}

#[cfg(test)]
mod fresh_quick_start_leader_binding_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    use crate::layout::worker_env::{CALLER_ENDPOINT_ENV, CALLER_PANE_ENV, CALLER_PROVIDER_ENV};
    use crate::transport::test_support::OfflineTransport;
    use crate::transport::{PaneId, PaneInfo, SessionName, WindowName};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::hermetic::HermeticTestEnv;

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[test]
    #[serial_test::serial(env)]
    fn admitted_worker_caller_uses_its_own_server_not_the_child_worker_server() {
        let env = HermeticTestEnv::enter_with_leader("worker-child-caller");
        let pane = std::env::var("TMUX_PANE").unwrap();
        let endpoint = crate::tmux_backend::socket_name_from_tmux_env().unwrap();
        let _provider = env.with_env(CALLER_PROVIDER_ENV, "fake");
        let _pane = env.with_env(CALLER_PANE_ENV, &pane);
        let _endpoint = env.with_env(CALLER_ENDPOINT_ENV, &endpoint);
        let child = OfflineTransport::new().with_tmux_endpoint("different-child-worker-server");
        assert_eq!(caller_tmux_endpoint(&child).as_deref(), Some(endpoint.as_str()));
        assert!(preflight_fresh_leader_identity(&child).is_none());
    }

    #[test]
    #[serial_test::serial(env)]
    fn depth_ignores_domain_names_and_active_team_without_owner_context() {
        let env = HermeticTestEnv::enter("depth-independent-domains");
        let workspace = env.workspace("ws");
        crate::state::persist::save_runtime_state(&workspace, &json!({
            "active_team_key": "existing",
            "teams": {
                "existing": {
                    "team_depth": 2,
                    "agents": {"worker": {"status": "running"}}
                }
            }
        })).unwrap();
        for name in [
            "market-research", "grandchildcare-research", "childcare-research",
            "childrens-library", "child", "child-independent", "grandchild",
        ] {
            let depth = quick_start_depth_guard(&workspace, &workspace, Some(name), true).unwrap();
            assert_eq!(depth.team_depth, 1, "{name}");
            assert_eq!(depth.parent_team_key, None, "{name}");
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn depth_uses_only_workspace_scoped_owner_context() {
        let env = HermeticTestEnv::enter("depth-owner-provenance");
        let workspace = env.workspace("ws");
        let foreign = env.workspace("foreign");
        crate::state::persist::save_runtime_state(&workspace, &json!({
            "active_team_key": "unrelated",
            "teams": {
                "parent": {"team_depth": 2},
                "unrelated": {"team_depth": 1}
            }
        })).unwrap();
        let _owner = env.with_env("TEAM_AGENT_OWNER_TEAM_ID", "parent");
        for name in ["market-research", "childcare-research", "grandchildcare-research"] {
            let unscoped = quick_start_depth_guard(&workspace, &workspace, Some(name), true).unwrap();
            assert_eq!(unscoped.parent_team_key, None);
            assert_eq!(unscoped.team_depth, 1);
            {
                let _scope = env.with_env("TEAM_AGENT_WORKSPACE", foreign.to_str().unwrap());
                let depth = quick_start_depth_guard(&workspace, &workspace, Some(name), true).unwrap();
                assert_eq!(depth.parent_team_key, None);
                assert_eq!(depth.team_depth, 1);
            }
            let _scope = env.with_env("TEAM_AGENT_WORKSPACE", workspace.to_str().unwrap());
            let depth = quick_start_depth_guard(&workspace, &workspace, Some(name), true).unwrap();
            assert_eq!(depth.parent_team_key.as_deref(), Some("parent"));
            assert_eq!(depth.team_depth, 3);
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn issue337_missing_caller_is_refused_before_any_launch_effect() {
        let env = HermeticTestEnv::enter("issue337-no-caller");
        env.scrub_tmux();
        env.assert_no_real_tmux();
        let transport = OfflineTransport::new();
        let refusal = preflight_fresh_leader_identity(&transport)
            .expect("a missing caller must not reach worker/coordinator spawn");
        assert!(refusal.1.iter().any(|reason| reason.contains("caller_pane_missing")));
        assert!(!env.home().join(".team").exists());
    }

    #[test]
    #[serial_test::serial(env)]
    fn issue337_typed_caller_still_requires_a_current_live_pane_observation() {
        let env = HermeticTestEnv::enter("issue337-unobservable-caller");
        env.scrub_tmux();
        env.assert_no_real_tmux();
        std::env::set_var("TMUX", "/private/tmp/issue337/default,1,0");
        std::env::set_var("TMUX_PANE", "%42");
        std::env::set_var(CALLER_PANE_ENV, "%42");
        std::env::set_var(CALLER_PROVIDER_ENV, "pi");
        std::env::set_var(CALLER_ENDPOINT_ENV, "/private/tmp/issue337/default");
        let transport = OfflineTransport::new().with_tmux_endpoint("/private/tmp/issue337/default");
        let refusal = preflight_fresh_leader_identity(&transport)
            .expect("typed identity is not a live pane observation");
        assert!(refusal.1.iter().any(|reason| reason.contains("unobservable") || reason.contains("not_live")));
        assert!(!env.home().join(".team").exists());
    }

    #[test]
    #[serial_test::serial(env)]
    fn issue337_fresh_start_without_caller_creates_no_runtime_or_worker() {
        let env = HermeticTestEnv::enter("issue337-zero-effects");
        env.scrub_tmux();
        env.assert_no_real_tmux();
        let workspace = env.workspace("ws");
        let team = workspace.join("roles");
        std::fs::create_dir_all(team.join("agents")).unwrap();
        std::fs::write(team.join("TEAM.md"), "---\nname: fresh\nobjective: test\nprovider: codex\n---\nTeam.\n").unwrap();
        std::fs::write(team.join("agents/worker.md"), "---\nname: worker\nrole: Worker\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\n---\nTest.\n").unwrap();
        let transport = OfflineTransport::new();
        let report = quick_start_with_transport_in_workspace(
            &workspace, &team, None, true, Some("fresh"), &transport,
        ).unwrap();
        assert!(matches!(report, QuickStartReport::PreflightBlocked { .. }));
        assert!(transport.spawn_records().is_empty());
        assert!(!workspace.join(".team/team.db").exists());
        assert!(!crate::state::persist::runtime_state_path(&workspace).exists());
        assert!(!crate::model::paths::runtime_spec_path(&workspace, "fresh").exists());
    }

    #[test]
    #[serial_test::serial(env)]
    fn issue337_exact_live_typed_caller_passes_readonly_preflight() {
        let env = HermeticTestEnv::enter("issue337-positive");
        env.scrub_tmux();
        env.assert_no_real_tmux();
        let _tmux = env.with_env("TMUX", "/private/tmp/issue337/default,1,0");
        let _pane = env.with_env("TMUX_PANE", "%1");
        let _provider = env.with_env(CALLER_PROVIDER_ENV, "pi");
        let _caller = env.with_env(CALLER_PANE_ENV, "%1");
        let _endpoint = env.with_env(CALLER_ENDPOINT_ENV, "/private/tmp/issue337/default");
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/private/tmp/issue337/default")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![caller_target(env.workspace("caller"), None)]);
        assert!(preflight_fresh_leader_identity(&transport).is_none());
        assert!(transport.spawn_records().is_empty());
    }

    // Any external agent CLI in a live tmux pane passes preflight with no
    // provider env; only a mistyped explicit provider stays unresolved.
    #[test]
    #[serial_test::serial(env)]
    fn generic_external_cli_caller_passes_preflight_without_provider_env() {
        let env = HermeticTestEnv::enter("generic-cli-preflight");
        env.scrub_tmux();
        env.assert_no_real_tmux();
        let _tmux = env.with_env("TMUX", "/private/tmp/generic-cli/default,1,0");
        let _pane = env.with_env("TMUX_PANE", "%1");
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/private/tmp/generic-cli/default")
            .with_pane_current_command("%1", "antigravity")
            .with_targets(vec![caller_target(env.workspace("caller"), None)]);
        assert!(preflight_fresh_leader_identity(&transport).is_none());
        let _explicit = env.with_env("TEAM_AGENT_LEADER_PROVIDER", "no-such-provider");
        let refusal = preflight_fresh_leader_identity(&transport)
            .expect("a mistyped explicit provider is never replaced");
        assert_eq!(refusal.1, vec!["stage=strict_provider reason=provider_unresolved".to_string()]);
        assert!(transport.spawn_records().is_empty());
    }

    #[test]
    fn bootstrap_binding_is_preserved_without_epoch_reset_or_takeover() {
        let bootstrap = json!({
            "team_owner": {"pane_id": "%0", "provider": "pi", "owner_epoch": 7, "claimed_via": "claim-leader"},
            "leader_receiver": {"pane_id": "%0", "status": "attached", "owner_epoch": 7},
            "owner_epoch": 7,
            "leader_client": {"diagnostic_only": true},
            "is_external_leader": true
        });
        let mut launched = json!({
            "team_key": "current", "agents": {"worker": {}},
            "team_owner": {"owner_epoch": 1, "claimed_via": "quick-start"},
            "leader_receiver": {"status": "pending"}, "owner_epoch": 1,
            "is_external_leader": false
        });
        preserve_quick_start_bootstrap_binding(&mut launched, &bootstrap, "current");
        for key in ["team_owner", "leader_receiver", "owner_epoch"] {
            assert_eq!(launched.get(key), bootstrap.get(key));
            assert_eq!(launched["teams"]["current"].get(key), bootstrap.get(key));
        }
        assert_eq!(
            launched.get("leader_client"),
            bootstrap.get("leader_client")
        );
        assert_eq!(launched.get("is_external_leader"), Some(&json!(true)));
        assert_eq!(launched["agents"], json!({"worker": {}}));
        let merged = super::super::state_projection::merge_workspace_team_state_with_key(
            &bootstrap, &launched, "current",
        );
        assert_eq!(
            merged["teams"]["current"]["team_owner"],
            bootstrap["team_owner"]
        );
        assert_eq!(merged["teams"]["current"]["owner_epoch"], json!(7));
    }

    #[test]
    #[serial_test::serial(env)]
    fn same_current_leader_bootstrap_reaches_fresh_preflight_without_mutating_seed() {
        let env = HermeticTestEnv::enter("current-bootstrap-preflight");
        env.scrub_tmux();
        env.assert_no_real_tmux();
        let workspace = std::env::temp_dir().join(format!(
            "ta-current-bootstrap-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let team = workspace.join(".team/current");
        std::fs::create_dir_all(team.join("agents")).unwrap();
        std::fs::write(
            team.join("TEAM.md"),
            "---\nname: current\nobjective: Bootstrap fixture.\n---\n",
        )
        .unwrap();
        std::fs::write(team.join("agents/worker.md"), "---\nname: worker\nrole: Worker\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\n---\nBounded fixture.\n").unwrap();
        let state_path = crate::state::persist::runtime_state_path(&workspace);
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        let state = json!({
            "active_team_key": "current", "team_key": "current", "tasks": [],
            "teams": {"current": {
                "agents": {}, "tasks": [], "session_name": null,
                "team_owner": {"pane_id": "%0", "provider": "pi", "owner_epoch": 1},
                "leader_receiver": {"pane_id": "%0", "status": "attached"}
            }}
        });
        std::fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        let before = std::fs::read(&state_path).unwrap();
        // The real entrypoint must reach its existing strict identity preflight,
        // not return ExistingRuntime merely because the launcher registered current.
        std::env::set_var("TMUX", "/private/tmp/bootstrap-test/default,1,0");
        std::env::set_var("TMUX_PANE", "%0");
        std::env::set_var(CALLER_PANE_ENV, "%0");
        std::env::set_var(CALLER_PROVIDER_ENV, "pi");
        std::env::set_var(
            CALLER_ENDPOINT_ENV,
            "/private/tmp/different-bootstrap/default",
        );
        let transport =
            OfflineTransport::new().with_tmux_endpoint("/private/tmp/bootstrap-test/default");
        let result = quick_start_with_transport_in_workspace(
            &workspace, &team, None, true, None, &transport,
        )
        .unwrap();
        assert!(
            matches!(result, QuickStartReport::PreflightBlocked { .. }),
            "unexpected outcome: {result:?}"
        );
        assert_eq!(std::fs::read(&state_path).unwrap(), before);
        assert!(!workspace.join(".team/team.db").exists());
        assert!(!crate::model::paths::runtime_spec_path(&workspace, "current").exists());
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    fn workspace_with_provider(tag: &str, provider: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ta-quick-start-bind-{tag}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        crate::state::persist::save_runtime_state(
            &path,
            &json!({
                "active_team_key": "fresh",
                "team_key": "fresh",
                "session_name": "team-fresh",
                "agents": {"sol": {"status": "running", "provider": provider}}
            }),
        )
        .unwrap();
        path
    }

    fn workspace(tag: &str) -> PathBuf {
        workspace_with_provider(tag, "codex")
    }

    struct MockOps {
        provider: String,
        pane: Option<String>,
        explicit_provider: Option<String>,
        endpoint: Option<String>,
        command: Option<String>,
        attach_ok: bool,
        register_ok: bool,
        readback_ok: bool,
        attach_calls: usize,
        register_calls: usize,
        readback_calls: usize,
        attached_provider: Option<crate::provider::Provider>,
        applied_grant: Option<(serde_json::Value, serde_json::Value)>,
        frozen_owner: Option<serde_json::Value>,
        frozen_receiver: Option<serde_json::Value>,
        last_expected_receiver: Option<serde_json::Value>,
        extra_state_keys: Vec<&'static str>,
    }

    impl Default for MockOps {
        fn default() -> Self {
            Self {
                provider: "codex".to_string(),
                pane: Some("%42".to_string()),
                explicit_provider: Some("codex".to_string()),
                endpoint: Some("/private/tmp/tmux-test/default".to_string()),
                command: Some("codex".to_string()),
                attach_ok: true,
                register_ok: true,
                readback_ok: true,
                attach_calls: 0,
                register_calls: 0,
                readback_calls: 0,
                attached_provider: None,
                applied_grant: None,
                frozen_owner: None,
                frozen_receiver: None,
                last_expected_receiver: None,
                extra_state_keys: Vec::new(),
            }
        }
    }

    impl MockOps {
        fn with_provider(provider: &str) -> Self {
            let mut ops = Self::default();
            ops.provider = provider.to_string();
            ops.explicit_provider = Some(provider.to_string());
            ops.command = Some(provider.to_string());
            ops
        }
    }

    impl FreshQuickStartLeaderBindingOps for MockOps {
        fn caller_pane(&mut self) -> Option<String> {
            self.pane.clone()
        }

        fn explicit_provider(&mut self) -> Option<String> {
            self.explicit_provider.clone()
        }

        fn tmux_endpoint(&mut self) -> Option<String> {
            self.endpoint.clone()
        }

        fn observe_command(&mut self, _pane: &PaneId) -> Option<String> {
            self.command.clone()
        }

        fn attach(
            &mut self,
            workspace: &Path,
            state: &mut serde_json::Value,
            pane: &PaneId,
            provider: crate::provider::Provider,
        ) -> bool {
            self.applied_grant = None;
            self.attach_calls += 1;
            self.attached_provider = Some(provider);
            if !self.attach_ok {
                state["failed_attach_mutation"] = json!(true);
                let _ = crate::state::persist::save_runtime_state(workspace, state);
                self.extra_state_keys.push("failed_attach_mutation");
                return false;
            }
            let team_key = state
                .get("active_team_key")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("fresh")
                .to_string();
            let expected_owner = self
                .frozen_owner
                .clone()
                .or_else(|| state.get("team_owner").cloned());
            let expected_receiver = self
                .frozen_receiver
                .clone()
                .or_else(|| state.get("leader_receiver").cloned());
            self.last_expected_receiver = expected_receiver.clone();
            let owner = expected_owner.clone().unwrap_or_else(|| {
                json!({
                    "pane_id": pane.as_str(),
                    "provider": self.provider.as_str(),
                    "leader_session_uuid": "uuid-fresh",
                    "owner_epoch": 1
                })
            });
            let owner_epoch = owner
                .get("owner_epoch")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let receiver = json!({
                "mode": "direct_tmux",
                "pane_id": pane.as_str(),
                "status": "attached",
                "provider": self.provider.as_str(),
                "leader_session_uuid": "uuid-fresh",
                "owner_epoch": owner_epoch,
                "tmux_socket": self.endpoint
            });
            state["leader_receiver"] = receiver.clone();
            state["team_owner"] = owner.clone();
            state["owner_epoch"] = json!(owner_epoch);
            state["teams"][team_key.as_str()]["leader_receiver"] = receiver.clone();
            state["teams"][team_key.as_str()]["team_owner"] = owner.clone();
            state["teams"][team_key.as_str()]["owner_epoch"] = json!(owner_epoch);
            let saved = match (expected_owner.as_ref(), expected_receiver.as_ref()) {
                (Some(expected_owner), Some(expected_receiver)) => {
                    crate::state::persist::save_runtime_state_with_receiver_authority_and_expected(
                        workspace,
                        state,
                        &team_key,
                        expected_owner,
                        expected_receiver,
                    )
                }
                _ => crate::state::persist::save_runtime_state_with_receiver_authority(
                    workspace, state, &team_key, None,
                ),
            };
            if saved.is_ok() {
                self.applied_grant = Some((owner, receiver));
                true
            } else {
                false
            }
        }

        fn applied_grant(&self) -> Option<(serde_json::Value, serde_json::Value)> {
            self.applied_grant.clone()
        }

        fn frozen_seed_receipt(&self) -> Option<(serde_json::Value, serde_json::Value)> {
            self.frozen_owner.clone().zip(self.frozen_receiver.clone())
        }

        fn this_attempt_extra_state_keys(&self) -> Vec<&'static str> {
            self.extra_state_keys.clone()
        }

        fn register(&mut self, workspace: &Path, team_key: &str) -> bool {
            self.register_calls += 1;
            let mut persisted = crate::state::persist::load_runtime_state(workspace).unwrap();
            assert_eq!(
                persisted
                    .get("teams")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|teams| teams.get(team_key))
                    .and_then(|team| team.get("leader_receiver"))
                    .and_then(|receiver| receiver.get("pane_id"))
                    .and_then(serde_json::Value::as_str),
                Some("%42")
            );
            if !self.register_ok {
                persisted["failed_registry_mutation"] = json!(true);
                crate::state::persist::save_runtime_state(workspace, &persisted).unwrap();
                self.extra_state_keys.push("failed_registry_mutation");
            }
            self.register_ok
        }

        fn canonical_readback(&mut self, workspace: &Path, team_key: &str) -> bool {
            self.readback_calls += 1;
            let mut persisted = crate::state::persist::load_runtime_state(workspace).unwrap();
            if !self.readback_ok {
                persisted["failed_readback_mutation"] = json!(true);
                crate::state::persist::save_runtime_state(workspace, &persisted).unwrap();
                self.extra_state_keys.push("failed_readback_mutation");
            }
            self.readback_ok
                && persisted
                    .get("teams")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|teams| teams.get(team_key))
                    .and_then(|team| team.get("leader_receiver"))
                    .is_some_and(|receiver| !receiver.is_null())
        }
    }

    #[test]
    fn fresh_binding_persists_then_registers_then_requires_canonical_readback_provider_independent()
    {
        let workspace = workspace("positive");
        let mut ops = MockOps::default();
        assert!(bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(
            ops.attached_provider,
            Some(crate::provider::Provider::Codex)
        );
        assert_eq!(ops.attach_calls, 1);
        assert_eq!(ops.register_calls, 1);
        assert_eq!(ops.readback_calls, 1);
        let state = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            state
                .get("teams")
                .and_then(serde_json::Value::as_object)
                .and_then(|teams| teams.get("fresh"))
                .and_then(|team| team.get("leader_receiver"))
                .and_then(|receiver| receiver.get("pane_id"))
                .and_then(serde_json::Value::as_str),
            Some("%42")
        );
        assert!(
            crate::event_log::EventLog::new(&workspace)
                .tail(0)
                .unwrap()
                .is_empty(),
            "successful bind must not emit a refusal event"
        );
    }

    fn seed_fresh_receipts(
        workspace: &std::path::Path,
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        let mut state = crate::state::persist::load_runtime_state(workspace).unwrap();
        let caller = crate::state::owner_gate::CallerIdentity {
            pane_id: "%42".to_string(),
            tmux_socket: None,
            provider: "codex".to_string(),
            machine_fingerprint: "fp".to_string(),
            leader_session_uuid: "uuid-fresh".to_string(),
            leader_session_uuid_source: "env".to_string(),
        };
        assert!(
            super::spec_state::seed_launched_owner_from_caller_with_provider_lookup(
                &mut state,
                caller,
                |_| None
            )
        );
        let owner = state
            .pointer("/teams/fresh/team_owner")
            .cloned()
            .expect("seed owner");
        let receiver = state
            .pointer("/teams/fresh/leader_receiver")
            .cloned()
            .expect("seed receiver");
        assert_eq!(
            receiver.get("status").and_then(serde_json::Value::as_str),
            Some("pending")
        );
        crate::state::persist::save_runtime_state(workspace, &state).unwrap();
        (state, owner, receiver)
    }

    #[test]
    #[serial_test::serial(env)]
    fn fresh_seed_exemption_requires_frozen_receiver_receipt() {
        let workspace = workspace("frozen-seed");
        let (_state, owner, frozen_receiver) = seed_fresh_receipts(&workspace);
        let mut ops = MockOps {
            frozen_owner: Some(owner.clone()),
            frozen_receiver: Some(frozen_receiver.clone()),
            ..MockOps::default()
        };
        assert!(
            bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&owner), &mut ops)
                .unwrap()
        );
        assert_eq!(ops.attach_calls, 1);
        assert_eq!(ops.last_expected_receiver, Some(frozen_receiver));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    #[serial_test::serial(env)]
    fn newer_pending_receiver_is_not_cas_expected() {
        let workspace = workspace("newer-pending");
        let (mut state, owner, frozen_receiver) = seed_fresh_receipts(&workspace);
        let mut newer = frozen_receiver.clone();
        newer["pane_id"] = json!("%99");
        newer["nonce"] = json!("winner");
        state["leader_receiver"] = newer.clone();
        state["teams"]["fresh"]["leader_receiver"] = newer.clone();
        crate::state::persist::save_runtime_state_with_receiver_authority(
            &workspace, &state, "fresh", None,
        )
        .unwrap();
        let on_disk = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            on_disk
                .pointer("/teams/fresh/leader_receiver")
                .cloned()
                .as_ref(),
            Some(&newer),
            "pending winner must be on disk before bind"
        );
        let mut ops = MockOps {
            frozen_owner: Some(owner.clone()),
            frozen_receiver: Some(frozen_receiver),
            ..MockOps::default()
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&owner), &mut ops)
                .unwrap()
        );
        assert_eq!(ops.attach_calls, 0);
        assert_eq!(ops.last_expected_receiver, None);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    #[serial_test::serial(env)]
    fn newer_attached_receiver_is_kept() {
        let workspace = workspace("newer-attached");
        let (mut state, owner, frozen_receiver) = seed_fresh_receipts(&workspace);
        let mut winner = frozen_receiver.clone();
        winner["status"] = json!("attached");
        winner["pane_id"] = json!("%99");
        state["leader_receiver"] = winner.clone();
        state["teams"]["fresh"]["leader_receiver"] = winner.clone();
        crate::state::persist::save_runtime_state_with_receiver_authority(
            &workspace, &state, "fresh", None,
        )
        .unwrap();
        let on_disk = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            on_disk
                .pointer("/teams/fresh/leader_receiver")
                .cloned()
                .as_ref(),
            Some(&winner),
            "attached winner must be on disk before bind"
        );
        let mut ops = MockOps {
            frozen_owner: Some(owner.clone()),
            frozen_receiver: Some(frozen_receiver),
            ..MockOps::default()
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&owner), &mut ops)
                .unwrap()
        );
        assert_eq!(ops.attach_calls, 0);
        assert_eq!(ops.last_expected_receiver, None);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn fresh_bind_refusal_event_keeps_first_safe_stage_and_reason() {
        for (case, expected_stage, expected_reason) in [
            ("missing_pane", "caller_pane", "caller_pane_missing"),
            (
                "empty_command",
                "command_observation",
                "command_unobservable",
            ),
            ("unknown_provider", "strict_provider", "provider_unresolved"),
            (
                "existing_owner",
                "persisted_binding",
                "persisted_binding_mismatch",
            ),
            ("attach_failure", "attach", "attach_failed"),
            (
                "registry_failure",
                "registry_register",
                "registry_register_failed",
            ),
            (
                "readback_failure",
                "registry_readback",
                "registry_readback_failed",
            ),
        ] {
            let workspace = workspace(case);
            let mut state = crate::state::persist::load_runtime_state(&workspace).unwrap();
            let mut ops = MockOps::default();
            match case {
                "missing_pane" => ops.pane = None,
                "empty_command" => ops.command = Some("  ".to_string()),
                // Only an explicit value naming no provider stays unresolved;
                // an unattributed command is a generic external CLI leader.
                "unknown_provider" => {
                    ops.explicit_provider = Some("unknown".to_string());
                    ops.command = Some("node".to_string());
                }
                "existing_owner" => state["team_owner"] = json!({"pane_id": "%old"}),
                "attach_failure" => ops.attach_ok = false,
                "registry_failure" => ops.register_ok = false,
                "readback_failure" => ops.readback_ok = false,
                _ => unreachable!(),
            }
            crate::state::persist::save_runtime_state(&workspace, &state).unwrap();

            assert!(
                !bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap()
            );
            let events = crate::event_log::EventLog::new(&workspace).tail(0).unwrap();
            assert_eq!(events.len(), 1, "{case} must emit one first-refusal event");
            assert_eq!(events[0]["event"], json!(FRESH_BIND_REFUSAL_EVENT));
            assert_eq!(
                events[0]["operation"],
                json!("fresh_quick_start_leader_bind")
            );
            assert_eq!(events[0]["team_key"], json!("fresh"));
            assert_eq!(events[0]["stage"], json!(expected_stage));
            assert_eq!(events[0]["reason"], json!(expected_reason));
            assert!(events[0].get("command").is_none());
            assert!(events[0].get("pane_id").is_none());
        }
    }

    #[test]
    fn scope_refusal_event_is_safe_and_targeted() {
        let empty_workspace = std::env::temp_dir().join(format!(
            "ta-quick-start-bind-scope-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&empty_workspace).unwrap();
        let mut ops = MockOps::default();
        assert!(
            !bind_fresh_quick_start_leader_with(&empty_workspace, "fresh", None, &mut ops).unwrap()
        );
        let events = crate::event_log::EventLog::new(&empty_workspace)
            .tail(0)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["stage"], json!("scope"));
        assert_eq!(events[0]["reason"], json!("scope_unresolved"));
        assert_eq!(events[0]["team_key"], json!("fresh"));
        assert!(events[0].get("error").is_none());
        assert!(events[0].get("argv").is_none());
        let _ = std::fs::remove_dir_all(empty_workspace);

        let workspace = workspace("scope-key-mismatch");
        let mut state = crate::state::persist::load_runtime_state(&workspace).unwrap();
        state["active_team_key"] = json!("fresh");
        state["teams"] = json!({"fresh": {"team_key": "fresh", "agents": {}}});
        crate::state::persist::save_runtime_state(&workspace, &state).unwrap();
        let mut ops = MockOps::default();
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "current", None, &mut ops).unwrap()
        );
        let events = crate::event_log::EventLog::new(&workspace).tail(0).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["stage"], json!("scope"));
        assert_eq!(events[0]["reason"], json!("scope_key_mismatch"));
    }

    #[test]
    fn every_pre_attach_refusal_is_byte_preserving_and_never_registers() {
        for case in [
            "missing_pane",
            "unverifiable_pane",
            "empty_command",
            "unknown_provider",
            "unknown_explicit_provider",
            "team_mismatch",
            "existing_owner",
            "existing_receiver",
            "provider_mismatch",
            "socket_mismatch",
            "workspace_mismatch",
            "dual_state_mismatch",
        ] {
            let workspace = workspace(case);
            let mut state = crate::state::persist::load_runtime_state(&workspace).unwrap();
            let mut ops = MockOps::default();
            let team_key = if case == "team_mismatch" {
                "other"
            } else {
                "fresh"
            };
            match case {
                "missing_pane" => ops.pane = None,
                "unverifiable_pane" => ops.command = None,
                "empty_command" => ops.command = Some("  ".to_string()),
                // An unattributed command alone now binds the generic leader;
                // only an explicit value naming no provider is refused.
                "unknown_provider" => {
                    ops.explicit_provider = Some("unknown".to_string());
                    ops.command = Some("node".to_string());
                }
                "unknown_explicit_provider" => {
                    ops.explicit_provider = Some("unknown".to_string());
                    ops.command = Some("codex".to_string());
                }
                "existing_owner" => state["team_owner"] = json!({"pane_id": "%old"}),
                "existing_receiver" => state["leader_receiver"] = json!({"pane_id": "%old"}),
                "provider_mismatch"
                | "socket_mismatch"
                | "workspace_mismatch"
                | "dual_state_mismatch" => {
                    state["workspace"] = json!(workspace);
                    state["team_owner"] = json!({
                        "pane_id": "%42", "provider": "codex",
                        "leader_session_uuid": "uuid-fresh", "owner_epoch": 1
                    });
                    state["leader_receiver"] = json!({
                        "mode": "direct_tmux", "status": "attached", "pane_id": "%42",
                        "provider": "codex", "leader_session_uuid": "uuid-fresh", "owner_epoch": 1,
                        "tmux_socket": "/private/tmp/tmux-test/default"
                    });
                    match case {
                        "provider_mismatch" => {
                            state["leader_receiver"]["provider"] = json!("claude")
                        }
                        "socket_mismatch" => {
                            state["leader_receiver"]["tmux_socket"] = json!("/tmp/other")
                        }
                        "workspace_mismatch" => state["workspace"] = json!(workspace.join("other")),
                        "dual_state_mismatch" => state["team_owner"]["owner_epoch"] = json!(2),
                        _ => unreachable!(),
                    }
                }
                "team_mismatch" => {}
                _ => unreachable!(),
            }
            crate::state::persist::save_runtime_state(&workspace, &state).unwrap();
            let before =
                std::fs::read(crate::state::persist::runtime_state_path(&workspace)).unwrap();
            assert!(
                !bind_fresh_quick_start_leader_with(&workspace, team_key, None, &mut ops).unwrap(),
                "{case} must refuse"
            );
            assert_eq!(
                before,
                std::fs::read(crate::state::persist::runtime_state_path(&workspace)).unwrap(),
                "{case} changed state bytes"
            );
            assert_eq!(ops.attach_calls, 0, "{case} reached attach");
            assert_eq!(ops.register_calls, 0, "{case} reached registry write");
            assert_eq!(ops.readback_calls, 0, "{case} reached readback");
        }
    }

    struct HomeGuard(Option<std::ffi::OsString>);

    impl HomeGuard {
        fn set(path: &Path) -> Self {
            let old = std::env::var_os("HOME");
            std::env::set_var("HOME", path);
            Self(old)
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            if let Some(value) = self.0.take() {
                std::env::set_var("HOME", value);
            } else {
                std::env::remove_var("HOME");
            }
        }
    }

    fn ambient_dual_state_workspace(tag: &str) -> PathBuf {
        let workspace = workspace(tag);
        let ambient = "/private/tmp/tmux-test/default";
        crate::state::persist::save_runtime_state(
            &workspace,
            &json!({
                "workspace": workspace,
                "active_team_key": "fresh",
                "team_key": "fresh",
                "session_name": "team-fresh",
                "agents": {"sol": {"status": "running", "provider": "codex"}},
                "teams": {
                    "current": {
                        "team_key": "current",
                        "session_name": "team-parent",
                        "agents": {}
                    },
                    "fresh": {
                        "workspace": workspace,
                        "team_key": "fresh",
                        "session_name": "team-fresh",
                        "agents": {"sol": {"status": "running", "provider": "codex"}},
                        "team_owner": {
                            "pane_id": "%42",
                            "provider": "codex",
                            "leader_session_uuid": "uuid-fresh",
                            "owner_epoch": 1
                        },
                        "leader_receiver": {
                            "mode": "direct_tmux",
                            "status": "attached",
                            "pane_id": "%42",
                            "provider": "codex",
                            "leader_session_uuid": "uuid-fresh",
                            "owner_epoch": 1,
                            "tmux_socket": ambient
                        },
                        "owner_epoch": 1
                    }
                }
            }),
        )
        .unwrap();
        workspace
    }

    struct AmbientRegistryOps {
        readback_ok: bool,
        attach_calls: usize,
        registry_receipt: Option<crate::leader::registry::RegistryWriteReceipt>,
    }

    impl FreshQuickStartLeaderBindingOps for AmbientRegistryOps {
        fn caller_pane(&mut self) -> Option<String> {
            Some("%42".to_string())
        }

        fn explicit_provider(&mut self) -> Option<String> {
            Some("codex".to_string())
        }

        fn tmux_endpoint(&mut self) -> Option<String> {
            Some("/private/tmp/tmux-test/default".to_string())
        }

        fn observe_command(&mut self, _pane: &PaneId) -> Option<String> {
            Some("codex".to_string())
        }

        fn attach(
            &mut self,
            _workspace: &Path,
            _state: &mut serde_json::Value,
            _pane: &PaneId,
            _provider: crate::provider::Provider,
        ) -> bool {
            self.attach_calls += 1;
            false
        }

        fn register(&mut self, workspace: &Path, team_key: &str) -> bool {
            let Some(outcome) = crate::leader::registry::register_binding_from_state_best_effort(
                workspace,
                Some(team_key),
                "quick-start",
            ) else {
                return false;
            };
            self.registry_receipt = outcome.receipt;
            outcome.status == "registered" && outcome.path.is_some()
        }

        fn registry_receipt(&self) -> Option<crate::leader::registry::RegistryWriteReceipt> {
            self.registry_receipt.clone()
        }

        fn canonical_readback(&mut self, workspace: &Path, team_key: &str) -> bool {
            self.readback_ok && launched_team_receiver_is_attached(workspace, team_key)
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn ambient_dual_state_registers_and_reads_back_when_workspace_socket_is_missing() {
        let workspace = ambient_dual_state_workspace("ambient-dual-state");
        let home = workspace.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _home = HomeGuard::set(&home);
        assert!(crate::tmux_backend::socket_probe_missing_for_workspace(
            &workspace
        ));
        let mut ops = AmbientRegistryOps {
            readback_ok: true,
            attach_calls: 0,
            registry_receipt: None,
        };
        let endpoint = "/private/tmp/tmux-test/default";
        let transport = OfflineTransport::default()
            .with_tmux_endpoint(endpoint)
            .with_targets(vec![PaneInfo {
                pane_id: PaneId::new("%42"),
                session: SessionName::new("s"),
                window_index: None,
                window_name: None,
                pane_index: None,
                tty: None,
                current_command: Some("codex".to_string()),
                current_path: Some(workspace.clone()),
                active: true,
                pane_pid: None,
                leader_env: Default::default(),
            }]);
        assert!(crate::transport_factory::with_leader_endpoint_transport(
            endpoint,
            transport,
            || bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops)
        )
        .unwrap());
        assert_eq!(
            ops.attach_calls, 0,
            "preseeded dual state must not reattach"
        );
        let path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        let entry: crate::leader::registry::LeaderRegistryEntry =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            entry
                .channel
                .get("tmux_socket")
                .and_then(serde_json::Value::as_str),
            Some("/private/tmp/tmux-test/default")
        );
    }

    #[test]
    fn historical_quick_start_owner_is_not_cleanup_authority() {
        let workspace = workspace("historical-quick-start-owner");
        let mut state = crate::state::persist::load_runtime_state(&workspace).unwrap();
        state["workspace"] = json!(workspace);
        state["team_owner"] = json!({
            "pane_id": "%old",
            "provider": "codex",
            "leader_session_uuid": "uuid-old",
            "owner_epoch": 4,
            "claimed_via": "quick-start"
        });
        state["leader_receiver"] = json!({
            "mode": "direct_tmux",
            "status": "attached",
            "pane_id": "%old",
            "provider": "codex",
            "leader_session_uuid": "uuid-old",
            "owner_epoch": 4,
            "tmux_socket": "/private/tmp/tmux-test/old"
        });
        crate::state::persist::save_runtime_state(&workspace, &state).unwrap();
        let before = std::fs::read(crate::state::persist::runtime_state_path(&workspace)).unwrap();
        let mut ops = MockOps::default();

        assert!(!bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(
            before,
            std::fs::read(crate::state::persist::runtime_state_path(&workspace)).unwrap(),
            "historical claimed_via alone must not authorize cleanup"
        );
    }

    fn matching_seed() -> serde_json::Value {
        json!({
            "pane_id": "%42",
            "provider": "codex",
            "leader_session_uuid": "uuid-fresh",
            "owner_epoch": 1,
            "claimed_via": "quick-start"
        })
    }

    fn matching_receiver() -> serde_json::Value {
        json!({
            "mode": "direct_tmux",
            "status": "attached",
            "pane_id": "%42",
            "provider": "codex",
            "leader_session_uuid": "uuid-fresh",
            "owner_epoch": 1,
            "tmux_socket": "/private/tmp/tmux-test/default"
        })
    }

    fn matching_pending_receiver() -> serde_json::Value {
        json!({
            "mode": "direct_tmux",
            "status": "pending",
            "discovery": "quick_start_seed",
            "pane_id": "%42",
            "provider": "codex",
            "leader_session_uuid": "uuid-fresh",
            "owner_epoch": 1,
            "tmux_socket": "/private/tmp/tmux-test/default"
        })
    }

    fn workspace_with_fresh_seed(tag: &str) -> (PathBuf, serde_json::Value) {
        let workspace = workspace(tag);
        let seed = matching_seed();
        crate::state::persist::save_runtime_state(
            &workspace,
            &json!({
                "workspace": workspace,
                "active_team_key": "fresh",
                "team_key": "fresh",
                "session_name": "team-fresh",
                "agents": {"sol": {"status": "running", "provider": "codex"}},
                "team_owner": seed,
                "leader_receiver": matching_pending_receiver(),
                "teams": {
                    "fresh": {
                        "workspace": workspace,
                        "team_key": "fresh",
                        "session_name": "team-fresh",
                        "agents": {"sol": {"status": "running", "provider": "codex"}},
                        "team_owner": seed,
                        "leader_receiver": matching_pending_receiver(),
                        "owner_epoch": 1
                    }
                }
            }),
        )
        .unwrap();
        let seed = crate::state::persist::load_runtime_state(&workspace).unwrap()["teams"]["fresh"]
            ["team_owner"]
            .clone();
        (workspace, seed)
    }

    fn workspace_with_matching_seed(tag: &str) -> (PathBuf, serde_json::Value) {
        let workspace = workspace(tag);
        let seed = matching_seed();
        crate::state::persist::save_runtime_state(
            &workspace,
            &json!({
                "workspace": workspace,
                "active_team_key": "fresh",
                "team_key": "fresh",
                "session_name": "team-fresh",
                "agents": {"sol": {"status": "running", "provider": "codex"}},
                "teams": {
                    "fresh": {
                        "workspace": workspace,
                        "team_key": "fresh",
                        "session_name": "team-fresh",
                        "agents": {"sol": {"status": "running", "provider": "codex"}},
                        "team_owner": seed,
                        "leader_receiver": matching_receiver(),
                        "owner_epoch": 1
                    }
                }
            }),
        )
        .unwrap();
        let seed = crate::state::persist::load_runtime_state(&workspace).unwrap()["teams"]["fresh"]
            ["team_owner"]
            .clone();
        (workspace, seed)
    }

    struct ConcurrentTakeover {
        owner: serde_json::Value,
        receiver: serde_json::Value,
        epoch: u64,
    }

    fn takeover_binding(epoch: u64) -> ConcurrentTakeover {
        ConcurrentTakeover {
            owner: json!({
                "pane_id": "%99",
                "provider": "codex",
                "leader_session_uuid": "uuid-other",
                "owner_epoch": epoch,
                "claimed_via": "claim-leader"
            }),
            receiver: json!({
                "mode": "direct_tmux",
                "status": "attached",
                "pane_id": "%99",
                "provider": "codex",
                "leader_session_uuid": "uuid-other",
                "owner_epoch": epoch,
                "tmux_socket": "/private/tmp/tmux-test/other"
            }),
            epoch,
        }
    }

    struct SeedCleanupOps {
        inner: MockOps,
        takeover: Option<ConcurrentTakeover>,
        poison_state_file: bool,
    }

    impl FreshQuickStartLeaderBindingOps for SeedCleanupOps {
        fn caller_pane(&mut self) -> Option<String> {
            self.inner.caller_pane()
        }

        fn explicit_provider(&mut self) -> Option<String> {
            self.inner.explicit_provider()
        }

        fn tmux_endpoint(&mut self) -> Option<String> {
            self.inner.tmux_endpoint()
        }

        fn observe_command(&mut self, pane: &PaneId) -> Option<String> {
            self.inner.observe_command(pane)
        }

        fn attach(
            &mut self,
            workspace: &Path,
            state: &mut serde_json::Value,
            pane: &PaneId,
            provider: crate::provider::Provider,
        ) -> bool {
            self.inner.attach(workspace, state, pane, provider)
        }

        fn applied_grant(&self) -> Option<(serde_json::Value, serde_json::Value)> {
            self.inner.applied_grant()
        }

        fn register(&mut self, workspace: &Path, team_key: &str) -> bool {
            self.inner.register_calls += 1;
            if let Some(takeover) = &self.takeover {
                let mut persisted = crate::state::persist::load_runtime_state(workspace).unwrap();
                persisted["teams"][team_key]["team_owner"] = takeover.owner.clone();
                persisted["teams"][team_key]["leader_receiver"] = takeover.receiver.clone();
                persisted["teams"][team_key]["owner_epoch"] = json!(takeover.epoch);
                crate::state::persist::save_runtime_state_with_receiver_authority(
                    workspace, &persisted, team_key, None,
                )
                .unwrap();
                assert_fresh_binding_kept(
                    &crate::state::persist::load_runtime_state(workspace).unwrap(),
                    takeover,
                );
            }
            if self.poison_state_file {
                let path = crate::state::persist::runtime_state_path(workspace);
                let _ = std::fs::remove_file(&path);
                std::fs::create_dir_all(&path).unwrap();
            }
            false
        }

        fn canonical_readback(&mut self, workspace: &Path, team_key: &str) -> bool {
            self.inner.canonical_readback(workspace, team_key)
        }
    }

    fn failed_register_ops(takeover: Option<ConcurrentTakeover>, poison: bool) -> SeedCleanupOps {
        SeedCleanupOps {
            inner: MockOps {
                register_ok: false,
                ..MockOps::default()
            },
            takeover,
            poison_state_file: poison,
        }
    }

    fn assert_fresh_binding_kept(persisted: &serde_json::Value, takeover: &ConcurrentTakeover) {
        assert_eq!(
            persisted["teams"]["fresh"]["team_owner"], takeover.owner,
            "concurrent team_owner must survive seeded cleanup"
        );
        assert_eq!(
            persisted["teams"]["fresh"]["leader_receiver"], takeover.receiver,
            "concurrent leader_receiver must survive seeded cleanup"
        );
        assert_eq!(
            persisted["teams"]["fresh"]["owner_epoch"],
            json!(takeover.epoch),
            "concurrent owner_epoch must survive seeded cleanup"
        );
    }

    #[test]
    fn seeded_cleanup_clears_exact_seed_through_bind_repository_entry() {
        let (workspace, seed) = workspace_with_fresh_seed("seed-cleanup-success");
        let mut ops = failed_register_ops(None, false);
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        assert_eq!(ops.inner.attach_calls, 1);
        assert_eq!(ops.inner.register_calls, 1);
        assert!(ops
            .inner
            .applied_grant
            .as_ref()
            .is_some_and(|(owner, receiver)| {
                owner == &seed
                    && receiver.get("pane_id").and_then(serde_json::Value::as_str) == Some("%42")
            }));
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert!(
            persisted
                .pointer("/teams/fresh/team_owner")
                .is_some_and(serde_json::Value::is_null),
            "matching seed must be cleared via bind/repository; got {}",
            persisted["teams"]["fresh"]["team_owner"]
        );
        assert!(persisted
            .pointer("/teams/fresh/leader_receiver")
            .is_some_and(serde_json::Value::is_null));
        assert_eq!(
            persisted["teams"]["fresh"]["owner_epoch"],
            json!(1),
            "seed cleanup must not bump owner_epoch"
        );
    }

    #[test]
    fn seeded_cleanup_preserves_equal_epoch_persisted_concurrent_owner() {
        let (workspace, seed) = workspace_with_matching_seed("seed-cleanup-concurrent");
        let takeover = takeover_binding(1);
        let mut ops = failed_register_ops(Some(takeover_binding(1)), false);
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        assert_fresh_binding_kept(
            &crate::state::persist::load_runtime_state(&workspace).unwrap(),
            &takeover,
        );
    }

    #[test]
    fn seeded_cleanup_preserves_epoch2_takeover_owner_receiver_epoch() {
        let (workspace, seed) = workspace_with_matching_seed("seed-cleanup-epoch2");
        let takeover = takeover_binding(2);
        let mut ops = failed_register_ops(Some(takeover_binding(2)), false);
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        assert_fresh_binding_kept(
            &crate::state::persist::load_runtime_state(&workspace).unwrap(),
            &takeover,
        );
    }

    #[test]
    fn seeded_cleanup_propagates_persist_error() {
        let (workspace, seed) = workspace_with_fresh_seed("seed-cleanup-persist-err");
        let mut ops = failed_register_ops(None, true);
        let error = bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
            .expect_err("poisoned state.json must surface cleanup persist failure");
        assert_eq!(ops.inner.attach_calls, 1);
        assert_eq!(ops.inner.register_calls, 1);
        assert!(ops
            .inner
            .applied_grant
            .as_ref()
            .is_some_and(|(owner, receiver)| {
                owner == &seed
                    && receiver.get("pane_id").and_then(serde_json::Value::as_str) == Some("%42")
            }));
        match error {
            LifecycleError::StatePersist(text) => {
                assert!(
                    text.contains("quick-start binding cleanup failed"),
                    "unexpected persist error: {text}"
                );
            }
            other => panic!("expected StatePersist, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(crate::state::persist::runtime_state_path(&workspace));
    }

    fn complete_normalized_state() -> serde_json::Value {
        json!({
            "active_team_key": "fresh",
            "team_key": "fresh",
            "session_name": "team-fresh",
            "agents": {
                "sol": {
                    "status": "running",
                    "provider": "codex",
                    "session_id": null,
                    "rollout_path": null,
                    "captured_at": null,
                    "captured_via": null,
                    "attribution_confidence": null,
                    "spawn_cwd": null
                }
            }
        })
    }

    fn persist_complete_normalized_baseline(workspace: &Path) -> (Vec<u8>, serde_json::Value) {
        let state = complete_normalized_state();
        let path = crate::state::persist::runtime_state_path(workspace);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
        let _ = crate::state::persist::load_runtime_state(workspace).unwrap();
        let raw = std::fs::read(&path).unwrap();
        let on_disk: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        for field in [
            "session_id",
            "rollout_path",
            "captured_at",
            "captured_via",
            "attribution_confidence",
            "spawn_cwd",
        ] {
            assert_eq!(
                on_disk.pointer(&format!("/agents/sol/{field}")),
                Some(&json!(null)),
                "normalized baseline missing {field}"
            );
        }
        assert_eq!(on_disk.get("team_key"), Some(&json!("fresh")));
        (raw, on_disk)
    }

    fn clear_exact_expected_bytes(baseline: &serde_json::Value) -> Vec<u8> {
        let mut expected = baseline.clone();
        expected["teams"] = json!({
            "fresh": {
                "leader_receiver": null,
                "team_owner": null,
                "owner_epoch": 1
            }
        });
        serde_json::to_string_pretty(&expected)
            .unwrap()
            .into_bytes()
    }

    fn assert_failure_rolls_back_this_attempt(
        case: &str,
        mut ops: MockOps,
        attach_calls: usize,
        register_calls: usize,
        readback_calls: usize,
        clear_exact: bool,
    ) {
        let workspace = workspace(case);
        let state_path = crate::state::persist::runtime_state_path(&workspace);
        let (before, baseline) = persist_complete_normalized_baseline(&workspace);
        let expected = if clear_exact {
            clear_exact_expected_bytes(&baseline)
        } else {
            before
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap(),
            "{case} must refuse"
        );
        assert_eq!(ops.attach_calls, attach_calls, "{case} attach_calls");
        assert_eq!(ops.register_calls, register_calls, "{case} register_calls");
        assert_eq!(ops.readback_calls, readback_calls, "{case} readback_calls");
        let after = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert!(
            after.get("failed_attach_mutation").is_none(),
            "{case} left failed_attach_mutation"
        );
        assert!(
            after.get("failed_registry_mutation").is_none(),
            "{case} left failed_registry_mutation"
        );
        assert!(
            after.get("failed_readback_mutation").is_none(),
            "{case} left failed_readback_mutation"
        );
        assert!(
            after
                .pointer("/teams/fresh/leader_receiver")
                .is_none_or(serde_json::Value::is_null),
            "{case} left a live leader_receiver"
        );
        assert!(
            after
                .pointer("/teams/fresh/team_owner")
                .is_none_or(serde_json::Value::is_null),
            "{case} left a live team_owner"
        );
        assert_eq!(
            std::fs::read(&state_path).unwrap(),
            expected,
            "{case} left partial state bytes"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn attach_failure_rolls_back_exact_state_bytes() {
        assert_failure_rolls_back_this_attempt(
            "attach-failure-only",
            MockOps {
                attach_ok: false,
                ..MockOps::default()
            },
            1,
            0,
            0,
            false,
        );
    }

    #[test]
    fn registry_failure_rolls_back_exact_state_bytes() {
        assert_failure_rolls_back_this_attempt(
            "registry-failure-only",
            MockOps {
                register_ok: false,
                ..MockOps::default()
            },
            1,
            1,
            0,
            true,
        );
    }

    #[test]
    fn attach_failure_keeps_unrelated_fields() {
        let workspace = workspace("unrelated-fields");
        let mut state = crate::state::persist::load_runtime_state(&workspace).unwrap();
        state["tasks"] = json!({"keep": true});
        crate::state::persist::save_runtime_state(&workspace, &state).unwrap();
        let mut ops = MockOps {
            attach_ok: false,
            ..MockOps::default()
        };
        assert!(!bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        let after = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(after.get("tasks"), Some(&json!({"keep": true})));
        assert!(after.get("failed_attach_mutation").is_none());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    fn complete_owner(pane: &str, provider: &str, uuid: &str, epoch: u64) -> serde_json::Value {
        json!({
            "pane_id": pane,
            "provider": provider,
            "leader_session_uuid": uuid,
            "owner_epoch": epoch
        })
    }

    fn complete_receiver(
        pane: &str,
        provider: &str,
        uuid: &str,
        epoch: u64,
        socket: &str,
    ) -> serde_json::Value {
        json!({
            "mode": "direct_tmux",
            "status": "attached",
            "pane_id": pane,
            "provider": provider,
            "leader_session_uuid": uuid,
            "owner_epoch": epoch,
            "tmux_socket": socket
        })
    }

    fn native_persisted_binding(workspace: &Path, socket: &str) -> serde_json::Value {
        let uuid = "9e1ceba443966bc206a776a7c621e808";
        json!({
            "workspace": workspace,
            "agents": {}, "tasks": [], "session_name": null,
            "team_owner": complete_owner("%0", "pi", uuid, 1),
            "leader_receiver": complete_receiver("%0", "pi", uuid, 1, socket)
        })
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn runtime_binding_endpoint_matches_caller_socket_without_redirecting_workers() {
        let hermetic = HermeticTestEnv::enter("runtime-caller-endpoint");
        let workspace = hermetic.root();
        let caller_socket = workspace.join("leader.sock");
        // Select the real caller-read backend without depending on a host tmux
        // server. This marker is not evidence of pane liveness.
        std::fs::write(&caller_socket, "fixture endpoint; no tmux server").unwrap();
        let caller_endpoint = caller_socket.to_str().unwrap();
        let tmux = hermetic.with_env("TMUX", &format!("{caller_endpoint},1,0"));
        let _pane = hermetic.with_env("TMUX_PANE", "%0");
        let worker_endpoint = "ta-fixture-workers";
        let transport = OfflineTransport::new()
            .with_tmux_endpoint(worker_endpoint)
            .with_pane_current_command("%0", "pi");
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: None,
        };
        let endpoint = ops.tmux_endpoint().unwrap();
        assert_eq!(endpoint, caller_endpoint);
        assert_eq!(
            caller_read_transport().unwrap().tmux_endpoint().as_deref(),
            Some(endpoint.as_str())
        );
        assert_eq!(transport.tmux_endpoint().as_deref(), Some(worker_endpoint));
        let state = native_persisted_binding(workspace, caller_endpoint);
        let before = state.clone();
        assert!(persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &PaneId::new("%0"),
            Provider::Pi,
            Some(&endpoint),
        ));
        assert_eq!(state, before);
        drop(tmux);
        assert!(caller_read_transport().is_none());
        assert_eq!(ops.tmux_endpoint().as_deref(), Some(worker_endpoint));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn runtime_binding_endpoint_rejects_foreign_socket_with_same_pane_identity() {
        let hermetic = HermeticTestEnv::enter("runtime-foreign-endpoint");
        let workspace = hermetic.root();
        let caller_socket = workspace.join("leader.sock");
        std::fs::write(&caller_socket, "fixture endpoint; no tmux server").unwrap();
        let caller_endpoint = caller_socket.to_str().unwrap();
        let _tmux = hermetic.with_env("TMUX", &format!("{caller_endpoint},1,0"));
        let _pane = hermetic.with_env("TMUX_PANE", "%0");
        let worker_endpoint = "ta-fixture-workers";
        let transport = OfflineTransport::new()
            .with_tmux_endpoint(worker_endpoint)
            .with_pane_current_command("%0", "pi");
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: None,
        };
        let endpoint = ops.tmux_endpoint().unwrap();
        assert_eq!(endpoint, caller_endpoint);
        let foreign_socket = workspace.join("foreign").join("leader.sock");
        for socket in [worker_endpoint, foreign_socket.to_str().unwrap()] {
            let state = native_persisted_binding(workspace, socket);
            let before = state.clone();
            // Both servers may have %0; the shared owner/provider/UUID/epoch
            // cannot make a foreign endpoint authoritative.
            assert!(!persisted_binding_matches_verified_pane(
                &state,
                workspace,
                &PaneId::new("%0"),
                Provider::Pi,
                Some(&endpoint),
            ));
            assert_eq!(state, before);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn native_persisted_binding_matches_workspace_short_socket_without_weakening_identity() {
        let hermetic = HermeticTestEnv::enter("native-persisted-socket");
        let workspace = hermetic.root();
        let transport = crate::tmux_backend::TmuxBackend::for_workspace(workspace);
        let endpoint = transport.tmux_endpoint().unwrap();
        let socket = crate::tmux_backend::socket_path_for_workspace(workspace).unwrap();
        let state = native_persisted_binding(workspace, socket.to_str().unwrap());
        let before = state.clone();
        let pane = PaneId::new("%0");
        assert_ne!(socket.to_str(), Some(endpoint.as_str()));
        assert!(persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &pane,
            Provider::Pi,
            Some(&endpoint),
        ));
        assert_eq!(state, before);
        assert!(!persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &PaneId::new("%1"),
            Provider::Pi,
            Some(&endpoint),
        ));
        assert!(!persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &pane,
            Provider::Codex,
            Some(&endpoint),
        ));
        for endpoint in [None, Some("")] {
            assert!(!persisted_binding_matches_verified_pane(
                &state,
                workspace,
                &pane,
                Provider::Pi,
                endpoint,
            ));
        }
        for (field, value) in [
            ("/team_owner/pane_id", json!("%1")),
            ("/leader_receiver/pane_id", json!("%1")),
            ("/team_owner/provider", json!("codex")),
            ("/leader_receiver/provider", json!("codex")),
            ("/team_owner/owner_epoch", json!(0)),
            ("/leader_receiver/owner_epoch", json!(2)),
            ("/team_owner/leader_session_uuid", json!("")),
            ("/leader_receiver/leader_session_uuid", json!("foreign")),
            ("/leader_receiver/status", json!("pending")),
            ("/leader_receiver/mode", json!("external")),
            ("/leader_receiver/tmux_socket", json!(null)),
            ("/leader_receiver/tmux_socket", json!("")),
            ("/workspace", json!(workspace.join("foreign"))),
        ] {
            let mut conflict = state.clone();
            *conflict.pointer_mut(field).unwrap() = value;
            assert!(
                !persisted_binding_matches_verified_pane(
                    &conflict,
                    workspace,
                    &pane,
                    Provider::Pi,
                    Some(&endpoint),
                ),
                "conflicting {field} must refuse"
            );
        }
        let mut unauthorized = state.clone();
        unauthorized["leader_receiver"]["authorized_team_workspace"] =
            json!(workspace.join("foreign"));
        assert!(!persisted_binding_matches_verified_pane(
            &unauthorized,
            workspace,
            &pane,
            Provider::Pi,
            Some(&endpoint),
        ));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn native_persisted_binding_rejects_same_socket_basename_in_foreign_root() {
        let hermetic = HermeticTestEnv::enter("native-persisted-foreign-root");
        let workspace = hermetic.root();
        let transport = crate::tmux_backend::TmuxBackend::for_workspace(workspace);
        let endpoint = transport.tmux_endpoint().unwrap();
        let foreign_socket = workspace.join("foreign-socket-root").join(&endpoint);
        let state = native_persisted_binding(workspace, foreign_socket.to_str().unwrap());
        assert_eq!(
            foreign_socket.file_name().unwrap().to_str(),
            Some(endpoint.as_str())
        );
        assert!(!persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &PaneId::new("%0"),
            Provider::Pi,
            Some(&endpoint),
        ));
        assert!(!quick_start_tmux_endpoints_match(
            foreign_socket.to_str().unwrap(),
            "default",
        ));
        assert!(!quick_start_tmux_endpoints_match(
            foreign_socket.to_str().unwrap(),
            "",
        ));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn native_persisted_binding_matches_full_socket_path_symlink_alias() {
        let hermetic = HermeticTestEnv::enter("native-persisted-path-alias");
        let workspace = hermetic.root();
        let root = workspace.join("socket-root");
        std::fs::create_dir_all(&root).unwrap();
        let alias = workspace.join("socket-alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let socket = root.join("ta-native.sock");
        std::fs::write(&socket, "fixture endpoint; no tmux server").unwrap();
        let state = native_persisted_binding(workspace, socket.to_str().unwrap());
        assert!(persisted_binding_matches_verified_pane(
            &state,
            workspace,
            &PaneId::new("%0"),
            Provider::Pi,
            alias.join("ta-native.sock").to_str(),
        ));
    }

    fn commit_fresh_binding(
        workspace: &Path,
        owner: &serde_json::Value,
        receiver: &serde_json::Value,
        epoch: u64,
    ) {
        let mut state = crate::state::persist::load_runtime_state(workspace).unwrap();
        state["teams"]["fresh"]["team_owner"] = owner.clone();
        state["teams"]["fresh"]["leader_receiver"] = receiver.clone();
        state["teams"]["fresh"]["owner_epoch"] = json!(epoch);
        crate::state::persist::save_runtime_state_with_receiver_authority(
            workspace, &state, "fresh", None,
        )
        .unwrap();
        let raw = std::fs::read(crate::state::persist::runtime_state_path(workspace)).unwrap();
        let on_disk: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            on_disk.pointer("/teams/fresh/team_owner"),
            Some(owner),
            "committed owner must equal predetermined pair"
        );
        assert_eq!(
            on_disk.pointer("/teams/fresh/leader_receiver"),
            Some(receiver),
            "committed receiver must equal predetermined pair"
        );
        assert_eq!(
            on_disk.pointer("/teams/fresh/owner_epoch"),
            Some(&json!(epoch)),
            "canonical epoch must match the pair"
        );
    }

    #[test]
    fn restore_exact_restores_previous_owner_receiver() {
        let workspace = workspace("restore-exact-prev");
        let _ = persist_complete_normalized_baseline(&workspace);
        let mut state = crate::state::persist::load_runtime_state(&workspace).unwrap();
        state["tasks"] = json!({"keep": true});
        crate::state::persist::save_runtime_state(&workspace, &state).unwrap();
        let previous_uuid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let previous_owner = complete_owner("%99", "codex", previous_uuid, 1);
        let previous_receiver =
            complete_receiver("%99", "codex", previous_uuid, 1, "/tmp/prev.sock");
        commit_fresh_binding(&workspace, &previous_owner, &previous_receiver, 1);
        let snapshot = super::BindingFileSnapshot::capture(
            crate::state::persist::runtime_state_path(&workspace),
        );
        let this_uuid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let this_owner = complete_owner("%42", "codex", this_uuid, 1);
        let this_receiver = complete_receiver(
            "%42",
            "codex",
            this_uuid,
            1,
            "/private/tmp/tmux-test/default",
        );
        commit_fresh_binding(&workspace, &this_owner, &this_receiver, 1);
        let this_receipt = (this_owner.clone(), this_receiver.clone());
        assert_ne!(this_owner, previous_owner);
        assert_ne!(this_receiver, previous_receiver);
        super::restore_this_attempt_state(
            &workspace,
            "fresh",
            Some(&snapshot),
            Some(&this_receipt),
            &[],
        )
        .unwrap();
        let after = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(after["teams"]["fresh"]["team_owner"], previous_owner);
        assert_eq!(
            after["teams"]["fresh"]["leader_receiver"],
            previous_receiver
        );
        assert_eq!(after["teams"]["fresh"]["owner_epoch"], json!(1));
        assert_eq!(after.get("tasks"), Some(&json!({"keep": true})));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn restore_exact_keeps_unmatched_winner() {
        let workspace = workspace("restore-exact-winner");
        let _ = persist_complete_normalized_baseline(&workspace);
        let previous_uuid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let previous_owner = complete_owner("%99", "codex", previous_uuid, 1);
        let previous_receiver =
            complete_receiver("%99", "codex", previous_uuid, 1, "/tmp/prev.sock");
        commit_fresh_binding(&workspace, &previous_owner, &previous_receiver, 1);
        let snapshot = super::BindingFileSnapshot::capture(
            crate::state::persist::runtime_state_path(&workspace),
        );
        let this_uuid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let this_owner = complete_owner("%42", "codex", this_uuid, 1);
        let this_receiver = complete_receiver(
            "%42",
            "codex",
            this_uuid,
            1,
            "/private/tmp/tmux-test/default",
        );
        commit_fresh_binding(&workspace, &this_owner, &this_receiver, 1);
        let this_receipt = (this_owner.clone(), this_receiver.clone());
        let winner_uuid = "cccccccccccccccccccccccccccccccc";
        let winner_owner = complete_owner("%7", "codex", winner_uuid, 2);
        let winner_receiver = complete_receiver("%7", "codex", winner_uuid, 2, "/tmp/win.sock");
        commit_fresh_binding(&workspace, &winner_owner, &winner_receiver, 2);
        assert_ne!(
            (winner_owner.clone(), winner_receiver.clone()),
            this_receipt
        );
        super::restore_this_attempt_state(
            &workspace,
            "fresh",
            Some(&snapshot),
            Some(&this_receipt),
            &[],
        )
        .unwrap();
        let after = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(after["teams"]["fresh"]["team_owner"], winner_owner);
        assert_eq!(after["teams"]["fresh"]["leader_receiver"], winner_receiver);
        assert_eq!(after["teams"]["fresh"]["owner_epoch"], json!(2));
        assert_ne!(after["teams"]["fresh"]["team_owner"], previous_owner);
        assert_ne!(
            after["teams"]["fresh"]["leader_receiver"],
            previous_receiver
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn readback_failure_rolls_back_exact_state_bytes() {
        assert_failure_rolls_back_this_attempt(
            "readback-failure-only",
            MockOps {
                readback_ok: false,
                ..MockOps::default()
            },
            1,
            1,
            1,
            true,
        );
    }

    #[test]
    fn socket_missing_hint_is_suppressed_only_for_selected_leader_env_transport() {
        assert!(!should_emit_workspace_socket_missing_hint(
            Some("leader_env"),
            true
        ));
        assert!(should_emit_workspace_socket_missing_hint(
            Some("workspace"),
            true
        ));
        assert!(should_emit_workspace_socket_missing_hint(None, true));
        assert!(!should_emit_workspace_socket_missing_hint(
            Some("workspace"),
            false
        ));
    }

    #[test]
    #[serial_test::serial(env)]
    fn failed_canonical_readback_removes_new_registry_bytes_and_preserves_dual_state_bytes() {
        let workspace = ambient_dual_state_workspace("ambient-readback-rollback");
        let home = workspace.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let _home = HomeGuard::set(&home);
        let state_path = crate::state::persist::runtime_state_path(&workspace);
        let before = std::fs::read(&state_path).unwrap();
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        let mut ops = AmbientRegistryOps {
            readback_ok: false,
            attach_calls: 0,
            registry_receipt: None,
        };
        assert!(!bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(std::fs::read(state_path).unwrap(), before);
        assert!(
            !registry_path.exists(),
            "failed readback left registry bytes"
        );
    }

    struct RecordingRuntimeOps<'a> {
        inner: RuntimeFreshQuickStartLeaderBindingOps<'a>,
        attached_provider: Option<crate::provider::Provider>,
        attach_calls: usize,
    }

    impl<'a> RecordingRuntimeOps<'a> {
        fn new(transport: &'a dyn Transport) -> Self {
            Self {
                inner: RuntimeFreshQuickStartLeaderBindingOps {
                    transport,
                    last_failure_reason: None,
                    cas_conflict: false,
                    applied_grant: None,
                    registry_receipt: None,
                    frozen_owner: None,
                    frozen_receiver: None,
                    nonce_writer: None,
                },
                attached_provider: None,
                attach_calls: 0,
            }
        }
    }

    impl FreshQuickStartLeaderBindingOps for RecordingRuntimeOps<'_> {
        fn caller_pane(&mut self) -> Option<String> {
            self.inner.caller_pane()
        }

        fn caller_resolution(&mut self) -> crate::layout::worker_env::CallerProviderResolution {
            self.inner.caller_resolution()
        }

        fn explicit_provider(&mut self) -> Option<String> {
            self.inner.explicit_provider()
        }

        fn tmux_endpoint(&mut self) -> Option<String> {
            self.inner.tmux_endpoint()
        }

        fn observe_command(&mut self, pane: &PaneId) -> Option<String> {
            self.inner.observe_command(pane)
        }

        fn attach(
            &mut self,
            workspace: &Path,
            state: &mut serde_json::Value,
            pane: &PaneId,
            provider: crate::provider::Provider,
        ) -> bool {
            self.attach_calls += 1;
            self.attached_provider = Some(provider);
            let wire = crate::provider::wire::provider_wire(provider);
            state["leader_receiver"] = json!({
                "mode": "direct_tmux",
                "pane_id": pane.as_str(),
                "status": "attached",
                "provider": wire,
                "leader_session_uuid": "uuid-fresh",
                "owner_epoch": 1,
                "tmux_socket": self.inner.tmux_endpoint()
            });
            state["team_owner"] = json!({
                "pane_id": pane.as_str(),
                "provider": wire,
                "leader_session_uuid": "uuid-fresh",
                "owner_epoch": 1
            });
            crate::state::persist::save_runtime_state(workspace, state).is_ok()
        }

        fn register(&mut self, _workspace: &Path, _team_key: &str) -> bool {
            true
        }

        fn canonical_readback(&mut self, _workspace: &Path, _team_key: &str) -> bool {
            true
        }
    }

    fn runtime_workspace_with_provider(
        hermetic: &HermeticTestEnv,
        tag: &str,
        provider: &str,
    ) -> PathBuf {
        let path = hermetic.workspace(tag);
        crate::state::persist::save_runtime_state(
            &path,
            &json!({
                "active_team_key": "fresh",
                "team_key": "fresh",
                "session_name": "team-fresh",
                "agents": {"sol": {"status": "running", "provider": provider}}
            }),
        )
        .unwrap();
        path
    }

    fn runtime_workspace(hermetic: &HermeticTestEnv, tag: &str) -> PathBuf {
        runtime_workspace_with_provider(hermetic, tag, "codex")
    }

    fn refusal_reason(workspace: &Path) -> Option<(String, String)> {
        let events = crate::event_log::EventLog::new(workspace).tail(0).unwrap();
        let event = events.last()?;
        Some((
            event
                .get("stage")
                .and_then(serde_json::Value::as_str)?
                .to_string(),
            event
                .get("reason")
                .and_then(serde_json::Value::as_str)?
                .to_string(),
        ))
    }

    fn seeded_runtime_owner(workspace: &Path) -> serde_json::Value {
        let mut state = crate::state::persist::load_runtime_state(workspace).unwrap();
        assert!(super::spec_state::seed_launched_owner_from_env(
            &mut state,
            Some("/tmp/tmux.sock")
        ));
        crate::state::persist::save_runtime_state(workspace, &state).unwrap();
        crate::state::persist::load_runtime_state(workspace)
            .unwrap()
            .pointer("/teams/fresh/team_owner")
            .cloned()
            .expect("seeded team owner")
    }

    fn caller_target(path: PathBuf, nonce: Option<&str>) -> PaneInfo {
        let mut leader_env = BTreeMap::new();
        if let Some(nonce) = nonce {
            leader_env.insert(
                crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY.to_string(),
                nonce.to_string(),
            );
        }
        PaneInfo {
            pane_id: PaneId::new("%1"),
            session: SessionName::new("parent"),
            window_index: Some(0),
            window_name: Some(WindowName::new("caller")),
            pane_index: Some(0),
            tty: Some("/dev/pts/1".to_string()),
            current_command: Some("bash".to_string()),
            current_path: Some(path),
            active: true,
            pane_pid: Some(101),
            leader_env,
        }
    }

    fn bind_seeded_caller(target: PaneInfo, hermetic_name: &str) -> (bool, Option<&'static str>) {
        let hermetic = HermeticTestEnv::enter(hermetic_name);
        let workspace = runtime_workspace(&hermetic, "fresh");
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target]);
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: None,
        };
        let ok = crate::transport_factory::with_leader_endpoint_transport(
            "/tmp/tmux.sock",
            transport.clone(),
            || bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops),
        )
        .unwrap();
        (ok, ops.last_failure_reason)
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_bind_ignores_pane_focus_for_same_live_caller() {
        let parent = std::env::temp_dir().join(format!(
            "ta-inactive-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&parent).unwrap();
        let mut focused = caller_target(parent.clone(), Some("shared-live-nonce"));
        focused.active = true;
        let (active_ok, active_reason) = bind_seeded_caller(focused, "runtime-focus-active");
        assert!(
            active_ok,
            "focused live caller must bind: {active_reason:?}"
        );

        let mut background = caller_target(parent, Some("shared-live-nonce"));
        background.active = false;
        let (inactive_ok, inactive_reason) =
            bind_seeded_caller(background, "runtime-focus-inactive");
        assert!(
            inactive_ok,
            "same live caller with pane_active=0 must still bind: {inactive_reason:?}"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_bind_dead_pane_still_refuses() {
        let hermetic = HermeticTestEnv::enter("runtime-dead-pane");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash");
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: None,
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        assert_eq!(ops.last_failure_reason, Some("caller_pane_not_live"));
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_bind_identity_mismatch_still_refuses() {
        let parent = std::env::temp_dir().join(format!(
            "ta-mismatch-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&parent).unwrap();
        let mut other_pane = caller_target(parent, Some("shared-live-nonce"));
        other_pane.pane_id = PaneId::new("%9");
        let (ok, reason) = bind_seeded_caller(other_pane, "runtime-identity-mismatch");
        assert!(!ok);
        assert_eq!(reason, Some("caller_pane_not_live"));
    }

    #[test]
    fn existing_runtime_view_uses_requested_bob_not_top_level_alice() {
        let state = json!({
            "agents": { "alice": { "window": "alice" } },
            "session_name": "team-alice",
            "tmux_endpoint": "/tmp/shared.sock",
            "teams": {
                "alice": {
                    "agents": { "alice": { "window": "alice" } },
                    "session_name": "team-alice"
                },
                "bob": {
                    "agents": { "bob": { "window": "bob" } },
                    "session_name": "team-bob"
                }
            }
        });
        let view = existing_runtime_identity_view(&state, Some("bob"));
        let ids = view
            .get("agents")
            .and_then(serde_json::Value::as_object)
            .map(|agents| agents.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        assert_eq!(ids, vec!["bob".to_string()]);
        assert_eq!(
            view.get("session_name").and_then(serde_json::Value::as_str),
            Some("team-bob")
        );
    }

    #[test]
    fn existing_runtime_view_empty_top_level_agents_still_emits_bob() {
        let state = json!({
            "agents": {},
            "teams": {
                "bob": {
                    "agents": { "bob": { "window": "bob" } },
                    "session_name": "team-bob"
                }
            }
        });
        let view = existing_runtime_identity_view(&state, Some("bob"));
        assert!(view
            .get("agents")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|agents| agents.contains_key("bob")));
    }

    #[test]
    fn existing_runtime_view_legacy_root_without_teams_map() {
        let state = json!({
            "agents": { "alice": { "window": "alice" } },
            "session_name": "team-alice"
        });
        let view = existing_runtime_identity_view(&state, Some("alice"));
        assert!(view
            .get("agents")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|agents| agents.contains_key("alice")));
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_bind_publishes_fresh_caller_authority_for_live_parent_pane() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-fresh-authority");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let target = caller_target(parent, Some("shared-live-nonce"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target.clone()]);
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: None,
        };
        assert!(crate::transport_factory::with_leader_endpoint_transport(
            "/tmp/tmux.sock",
            transport.clone(),
            || bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
        )
        .unwrap());
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        let receiver = persisted
            .pointer("/teams/fresh/leader_receiver")
            .cloned()
            .expect("published receiver");
        assert_eq!(receiver["scope_authority"], json!("fresh_caller"));
        assert_eq!(receiver["binding_nonce"], json!("shared-live-nonce"));
        assert_eq!(
            receiver["authorized_team_workspace"],
            json!(workspace.to_string_lossy().to_string())
        );
        assert_eq!(receiver["owner_epoch"], json!(1));
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        let registry: crate::leader::registry::LeaderRegistryEntry =
            serde_json::from_slice(&std::fs::read(registry_path).unwrap()).unwrap();
        assert_eq!(registry.channel["scope_authority"], json!("fresh_caller"));
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(&workspace, &receiver, &transport),
            crate::messaging::LeaderChannelResolution::Live(_)
        ));

        let mut stale_target = target.clone();
        stale_target.leader_env.insert(
            crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY.to_string(),
            "stale-live-nonce".to_string(),
        );
        let stale_transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_targets(vec![stale_target]);
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(&workspace, &receiver, &stale_transport),
            crate::messaging::LeaderChannelResolution::Unbound(
                crate::messaging::LeaderChannelUnbound::PaneWorkspaceMismatch(_)
            )
        ));

        let missing_target = caller_target(hermetic.root().join("parent"), None);
        let missing_transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_targets(vec![missing_target]);
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(
                &workspace,
                &receiver,
                &missing_transport
            ),
            crate::messaging::LeaderChannelResolution::Unbound(
                crate::messaging::LeaderChannelUnbound::PaneWorkspaceMismatch(_)
            )
        ));

        let mut missing_authority_receiver = receiver.clone();
        missing_authority_receiver
            .as_object_mut()
            .unwrap()
            .remove("scope_authority");
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(
                &workspace,
                &missing_authority_receiver,
                &transport
            ),
            crate::messaging::LeaderChannelResolution::Unbound(
                crate::messaging::LeaderChannelUnbound::PaneWorkspaceMismatch(_)
            )
        ));

        let mut foreign_receiver = receiver.clone();
        foreign_receiver["authorized_team_workspace"] = json!(hermetic
            .root()
            .join("foreign")
            .to_string_lossy()
            .to_string());
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(
                &workspace,
                &foreign_receiver,
                &transport
            ),
            crate::messaging::LeaderChannelResolution::Unbound(
                crate::messaging::LeaderChannelUnbound::PaneWorkspaceMismatch(_)
            )
        ));

        let wrong_socket_transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/other.sock")
            .with_targets(vec![target]);
        assert_eq!(
            crate::messaging::resolve_live_leader_channel(
                &workspace,
                &receiver,
                &wrong_socket_transport
            ),
            crate::messaging::LeaderChannelResolution::Unbound(
                crate::messaging::LeaderChannelUnbound::EndpointMismatch
            )
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_children_reuse_live_pane_nonce_without_overwrite() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-shared-nonce");
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let target_without_nonce = caller_target(parent.clone(), None);
        let target_with_winner = caller_target(parent, Some("writer-winner"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target_with_winner.clone()])
            .with_target_snapshots(vec![vec![target_without_nonce]]);
        let first_workspace = runtime_workspace(&hermetic, "child-a");
        let second_workspace = runtime_workspace(&hermetic, "child-b");
        let first_seed = seeded_runtime_owner(&first_workspace);
        let second_seed = seeded_runtime_owner(&second_workspace);
        let mut first_ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: Some(&nonce_writer_winner),
        };
        assert!(crate::transport_factory::with_leader_endpoint_transport(
            "/tmp/tmux.sock",
            transport.clone(),
            || bind_fresh_quick_start_leader_with(
                &first_workspace,
                "fresh",
                Some(&first_seed),
                &mut first_ops
            )
        )
        .unwrap());
        let mut second_ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: Some(&nonce_writer_winner),
        };
        assert!(crate::transport_factory::with_leader_endpoint_transport(
            "/tmp/tmux.sock",
            transport.clone(),
            || bind_fresh_quick_start_leader_with(
                &second_workspace,
                "fresh",
                Some(&second_seed),
                &mut second_ops
            )
        )
        .unwrap());
        let first_receiver = crate::state::persist::load_runtime_state(&first_workspace).unwrap();
        let second_receiver = crate::state::persist::load_runtime_state(&second_workspace).unwrap();
        assert_eq!(
            first_receiver
                .pointer("/teams/fresh/leader_receiver/binding_nonce")
                .and_then(serde_json::Value::as_str),
            Some("writer-winner")
        );
        assert_eq!(
            second_receiver
                .pointer("/teams/fresh/leader_receiver/binding_nonce")
                .and_then(serde_json::Value::as_str),
            Some("writer-winner")
        );
        let first_channel = first_receiver
            .pointer("/teams/fresh/leader_receiver")
            .expect("first receiver");
        let second_channel = second_receiver
            .pointer("/teams/fresh/leader_receiver")
            .expect("second receiver");
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(
                &first_workspace,
                first_channel,
                &transport
            ),
            crate::messaging::LeaderChannelResolution::Live(_)
        ));
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(
                &second_workspace,
                second_channel,
                &transport
            ),
            crate::messaging::LeaderChannelResolution::Live(_)
        ));
    }

    struct RuntimeCommitFailureOps<'a> {
        inner: RuntimeFreshQuickStartLeaderBindingOps<'a>,
        register_ok: bool,
        readback_ok: bool,
        publish_winner_after_register: bool,
        break_event_log: bool,
        break_registry_lock: bool,
        break_registry_read: bool,
    }

    impl FreshQuickStartLeaderBindingOps for RuntimeCommitFailureOps<'_> {
        fn caller_pane(&mut self) -> Option<String> {
            self.inner.caller_pane()
        }

        fn caller_resolution(&mut self) -> crate::layout::worker_env::CallerProviderResolution {
            self.inner.caller_resolution()
        }

        fn explicit_provider(&mut self) -> Option<String> {
            self.inner.explicit_provider()
        }

        fn tmux_endpoint(&mut self) -> Option<String> {
            self.inner.tmux_endpoint()
        }

        fn observe_command(&mut self, pane: &PaneId) -> Option<String> {
            self.inner.observe_command(pane)
        }

        fn attach(
            &mut self,
            workspace: &Path,
            state: &mut serde_json::Value,
            pane: &PaneId,
            provider: crate::provider::Provider,
        ) -> bool {
            if self.break_event_log {
                let event_path = crate::model::paths::logs_dir(workspace).join("events.jsonl");
                let _ = std::fs::remove_file(&event_path);
                std::fs::create_dir_all(&event_path).unwrap();
            }
            self.inner.attach(workspace, state, pane, provider)
        }

        fn attach_cas_conflict(&self) -> bool {
            self.inner.attach_cas_conflict()
        }

        fn applied_grant(&self) -> Option<(serde_json::Value, serde_json::Value)> {
            self.inner.applied_grant()
        }

        fn registry_receipt(&self) -> Option<crate::leader::registry::RegistryWriteReceipt> {
            self.inner.registry_receipt()
        }

        fn register(&mut self, workspace: &Path, team_key: &str) -> bool {
            let registered = self.inner.register(workspace, team_key);
            if !self.register_ok {
                return false;
            }
            if self.break_registry_lock {
                let lock_path = crate::leader::registry::registry_dir()
                    .expect("registry dir")
                    .join(".registry.lock");
                let _ = std::fs::remove_file(&lock_path);
                std::fs::create_dir_all(&lock_path).unwrap();
            }
            if self.break_registry_read {
                if let Some(receipt) = self.inner.registry_receipt() {
                    let _ = std::fs::remove_file(&receipt.path);
                    std::fs::create_dir_all(&receipt.path).unwrap();
                }
            }
            if registered && self.publish_winner_after_register {
                let mut winner = crate::state::persist::load_runtime_state(workspace).unwrap();
                winner["teams"][team_key]["leader_receiver"]["pane_id"] = json!("%winner");
                crate::state::persist::save_runtime_state_with_receiver_authority(
                    workspace, &winner, team_key, None,
                )
                .unwrap();
                let _ = crate::leader::registry::register_binding_from_state_best_effort(
                    workspace,
                    Some(team_key),
                    "concurrent",
                );
            }
            registered
        }

        fn canonical_readback(&mut self, workspace: &Path, team_key: &str) -> bool {
            self.readback_ok && self.inner.canonical_readback(workspace, team_key)
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_register_failure_rolls_back_child_authority() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-rollback");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let target_without_nonce = caller_target(parent.clone(), None);
        let target_with_nonce = caller_target(parent, Some("writer-winner"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target_with_nonce.clone()])
            .with_target_snapshots(vec![vec![target_without_nonce], vec![target_with_nonce]]);
        let mut ops = RuntimeCommitFailureOps {
            inner: RuntimeFreshQuickStartLeaderBindingOps {
                transport: &transport,
                last_failure_reason: None,
                cas_conflict: false,
                applied_grant: None,
                registry_receipt: None,
                frozen_owner: None,
                frozen_receiver: None,
                nonce_writer: Some(&nonce_writer_winner),
            },
            register_ok: false,
            readback_ok: true,
            publish_winner_after_register: false,
            break_event_log: false,
            break_registry_lock: false,
            break_registry_read: false,
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert!(persisted
            .pointer("/teams/fresh/team_owner")
            .is_some_and(serde_json::Value::is_null));
        assert!(persisted
            .pointer("/teams/fresh/leader_receiver")
            .is_some_and(serde_json::Value::is_null));
        assert!(!persisted.to_string().contains("fresh_caller"));
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        assert!(
            !registry_path.exists(),
            "failed child grant left registry row"
        );
        let observed = transport.list_targets().unwrap();
        assert_eq!(
            observed[0]
                .leader_env
                .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                .map(String::as_str),
            Some("writer-winner"),
            "failed child bind must not remove the shared first-writer marker"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_post_save_event_error_rolls_back_applied_grant() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-post-save-event-error");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let target = caller_target(parent, Some("post-save-event-nonce"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target]);
        let mut ops = RuntimeCommitFailureOps {
            inner: RuntimeFreshQuickStartLeaderBindingOps {
                transport: &transport,
                last_failure_reason: None,
                cas_conflict: false,
                applied_grant: None,
                registry_receipt: None,
                frozen_owner: None,
                frozen_receiver: None,
                nonce_writer: None,
            },
            register_ok: true,
            readback_ok: true,
            publish_winner_after_register: false,
            break_event_log: true,
            break_registry_lock: false,
            break_registry_read: false,
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops,)
                .unwrap()
        );
        assert_eq!(
            ops.inner.last_failure_reason,
            Some("attach_event_log_failed")
        );
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert!(persisted
            .pointer("/teams/fresh/team_owner")
            .is_some_and(serde_json::Value::is_null));
        assert!(persisted
            .pointer("/teams/fresh/leader_receiver")
            .is_some_and(serde_json::Value::is_null));
        assert!(!persisted.to_string().contains("fresh_caller"));
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        assert!(!registry_path.exists());
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_nonce_change_before_readback_rolls_back_child_authority() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-nonce-drift");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let first_target = caller_target(parent.clone(), Some("before-readback"));
        let mut changed_target = first_target.clone();
        changed_target.leader_env.insert(
            crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY.to_string(),
            "after-readback".to_string(),
        );
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_target_snapshots(vec![vec![first_target], vec![changed_target]]);
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: None,
        };
        assert!(!crate::transport_factory::with_leader_endpoint_transport(
            "/tmp/tmux.sock",
            transport.clone(),
            || bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
        )
        .unwrap());
        assert_eq!(
            ops.last_failure_reason,
            Some("receiver_live_channel_unavailable")
        );
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert!(persisted
            .pointer("/teams/fresh/team_owner")
            .is_some_and(serde_json::Value::is_null));
        assert!(persisted
            .pointer("/teams/fresh/leader_receiver")
            .is_some_and(serde_json::Value::is_null));
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        assert!(!registry_path.exists());
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_readback_failure_rolls_back_registry_and_child_authority() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-readback-rollback");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let target = caller_target(parent, Some("readback-nonce"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target]);
        let mut ops = RuntimeCommitFailureOps {
            inner: RuntimeFreshQuickStartLeaderBindingOps {
                transport: &transport,
                last_failure_reason: None,
                cas_conflict: false,
                applied_grant: None,
                registry_receipt: None,
                frozen_owner: None,
                frozen_receiver: None,
                nonce_writer: None,
            },
            register_ok: true,
            readback_ok: false,
            publish_winner_after_register: false,
            break_event_log: false,
            break_registry_lock: false,
            break_registry_read: false,
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert!(persisted
            .pointer("/teams/fresh/team_owner")
            .is_some_and(serde_json::Value::is_null));
        assert!(persisted
            .pointer("/teams/fresh/leader_receiver")
            .is_some_and(serde_json::Value::is_null));
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        assert!(
            !registry_path.exists(),
            "readback failure left registry row"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_readback_rollback_preserves_concurrent_registry_winner() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-readback-winner");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let target = caller_target(parent, Some("readback-winner-nonce"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target]);
        let mut ops = RuntimeCommitFailureOps {
            inner: RuntimeFreshQuickStartLeaderBindingOps {
                transport: &transport,
                last_failure_reason: None,
                cas_conflict: false,
                applied_grant: None,
                registry_receipt: None,
                frozen_owner: None,
                frozen_receiver: None,
                nonce_writer: None,
            },
            register_ok: true,
            readback_ok: false,
            publish_winner_after_register: true,
            break_event_log: false,
            break_registry_lock: false,
            break_registry_read: false,
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops,)
                .unwrap()
        );
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            persisted
                .pointer("/teams/fresh/team_owner/pane_id")
                .and_then(serde_json::Value::as_str),
            Some("%1"),
            "same-owner winner must retain the owner"
        );
        assert_eq!(
            persisted
                .pointer("/teams/fresh/leader_receiver/pane_id")
                .and_then(serde_json::Value::as_str),
            Some("%winner"),
            "rollback must not clear a newer receiver"
        );
        assert_eq!(
            persisted
                .pointer("/teams/fresh/leader_receiver/owner_epoch")
                .and_then(serde_json::Value::as_u64),
            Some(1),
            "rollback must preserve the winner epoch"
        );
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        let winner: crate::leader::registry::LeaderRegistryEntry =
            serde_json::from_slice(&std::fs::read(registry_path).unwrap()).unwrap();
        assert_eq!(winner.channel["pane_id"], json!("%winner"));
        assert_eq!(winner.source, "concurrent");
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_runtime_registry_rollback_errors_are_visible_after_state_cleanup() {
        for (tag, break_registry_lock, break_registry_read) in
            [("lock", true, false), ("read", false, true)]
        {
            let hermetic =
                HermeticTestEnv::enter(&format!("runtime-seeded-registry-rollback-{tag}"));
            let workspace = runtime_workspace(&hermetic, "fresh");
            let parent = hermetic.root().join("parent");
            std::fs::create_dir_all(&parent).unwrap();
            let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
            let _pane = hermetic.with_env("TMUX_PANE", "%1");
            let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
            let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
            let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
            let seed = seeded_runtime_owner(&workspace);
            let target = caller_target(parent, Some("rollback-error-nonce"));
            let transport = OfflineTransport::new()
                .with_tmux_endpoint("/tmp/tmux.sock")
                .with_pane_current_command("%1", "bash")
                .with_targets(vec![target]);
            let mut ops = RuntimeCommitFailureOps {
                inner: RuntimeFreshQuickStartLeaderBindingOps {
                    transport: &transport,
                    last_failure_reason: None,
                    cas_conflict: false,
                    applied_grant: None,
                    registry_receipt: None,
                    frozen_owner: None,
                    frozen_receiver: None,
                    nonce_writer: None,
                },
                register_ok: true,
                readback_ok: false,
                publish_winner_after_register: false,
                break_event_log: false,
                break_registry_lock,
                break_registry_read,
            };
            let error =
                bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                    .expect_err("registry rollback failure must be visible");
            assert!(error
                .to_string()
                .contains("quick-start registry rollback failed"));
            let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
            assert!(persisted
                .pointer("/teams/fresh/team_owner")
                .is_some_and(serde_json::Value::is_null));
            assert!(persisted
                .pointer("/teams/fresh/leader_receiver")
                .is_some_and(serde_json::Value::is_null));
            assert!(!persisted.to_string().contains("fresh_caller"));
        }
    }

    fn nonce_writer_winner(
        _endpoint: &str,
        _pane: &PaneId,
        _candidate: &str,
    ) -> Result<String, crate::leader::LeaderError> {
        Ok("writer-winner".to_string())
    }

    fn nonce_writer_failure(
        _endpoint: &str,
        _pane: &PaneId,
        _candidate: &str,
    ) -> Result<String, crate::leader::LeaderError> {
        Err(crate::leader::LeaderError::Tmux(
            "conditional nonce writer failed".to_string(),
        ))
    }

    #[test]
    #[serial_test::serial(env)]
    fn runtime_missing_verified_pane_observation_refuses_and_cleans_seed() {
        for (tag, observation, expected_reason) in [
            ("list-error", "list-error", "caller_pane_unobservable"),
            ("pane-absent", "pane-absent", "caller_pane_not_live"),
            ("cwd-missing", "cwd-missing", "caller_cwd_unobservable"),
        ] {
            let hermetic = HermeticTestEnv::enter(&format!("runtime-observation-{tag}"));
            let workspace = runtime_workspace(&hermetic, "fresh");
            let parent = hermetic.root().join("parent");
            std::fs::create_dir_all(&parent).unwrap();
            let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
            let _pane = hermetic.with_env("TMUX_PANE", "%1");
            let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
            let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
            let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
            let seed = seeded_runtime_owner(&workspace);
            let mut transport = OfflineTransport::new()
                .with_tmux_endpoint("/tmp/tmux.sock")
                .with_pane_current_command("%1", "bash");
            match observation {
                "list-error" => {
                    transport = transport.with_list_targets_error("pane query failed");
                }
                "pane-absent" => {}
                "cwd-missing" => {
                    let mut target = caller_target(parent, None);
                    target.current_path = None;
                    transport = transport.with_targets(vec![target]);
                }
                _ => unreachable!(),
            }
            let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
                transport: &transport,
                last_failure_reason: None,
                cas_conflict: false,
                applied_grant: None,
                registry_receipt: None,
                frozen_owner: None,
                frozen_receiver: None,
                nonce_writer: None,
            };
            assert!(!bind_fresh_quick_start_leader_with(
                &workspace,
                "fresh",
                Some(&seed),
                &mut ops
            )
            .unwrap());
            assert_eq!(ops.last_failure_reason, Some(expected_reason));
            assert_eq!(
                refusal_reason(&workspace).map(|(_, reason)| reason),
                Some(expected_reason.to_string())
            );
            let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
            assert!(persisted
                .pointer("/teams/fresh/team_owner")
                .is_some_and(serde_json::Value::is_null));
            assert!(persisted
                .pointer("/teams/fresh/leader_receiver")
                .is_some_and(serde_json::Value::is_null));
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn first_nonce_writer_is_product_generated_and_consumer_live_provider_independent() {
        let hermetic = HermeticTestEnv::enter("runtime-first-nonce-writer");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let mut state =
            crate::state::projection::resolve_runtime_team_scope(&workspace, Some("fresh"))
                .unwrap()
                .state;
        let expected_owner = state["team_owner"].clone();
        let expected_receiver = state["leader_receiver"].clone();
        let target = caller_target(parent.clone(), None);
        let event_log = crate::event_log::EventLog::new(&workspace);
        let (receiver, _) = crate::leader::attach_leader_to_state_with_target_and_controls(
            &workspace,
            &mut state,
            Some(&PaneId::new("%1")),
            crate::provider::Provider::Codex,
            &event_log,
            crate::leader::LeaseSource::QuickStart,
            true,
            Some(&target),
            Some(&expected_owner),
            Some(&expected_receiver),
            Some(&nonce_writer_winner),
        )
        .unwrap();
        let receiver = serde_json::to_value(receiver).unwrap();
        assert_eq!(receiver["binding_nonce"], json!("writer-winner"));
        let observed = caller_target(parent, Some("writer-winner"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_targets(vec![observed]);
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(&workspace, &receiver, &transport),
            crate::messaging::LeaderChannelResolution::Live(_)
        ));

        let workspace = runtime_workspace(&hermetic, "writer-failure");
        let seed = seeded_runtime_owner(&workspace);
        let mut state =
            crate::state::projection::resolve_runtime_team_scope(&workspace, Some("fresh"))
                .unwrap()
                .state;
        let expected_owner = state["team_owner"].clone();
        let expected_receiver = state["leader_receiver"].clone();
        let target = caller_target(hermetic.root().join("parent"), None);
        let result = crate::leader::attach_leader_to_state_with_target_and_controls(
            &workspace,
            &mut state,
            Some(&PaneId::new("%1")),
            crate::provider::Provider::Codex,
            &crate::event_log::EventLog::new(&workspace),
            crate::leader::LeaseSource::QuickStart,
            true,
            Some(&target),
            Some(&expected_owner),
            Some(&expected_receiver),
            Some(&nonce_writer_failure),
        );
        assert!(result.is_err());
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            persisted.pointer("/teams/fresh/leader_receiver/binding_nonce"),
            None
        );
        assert!(!persisted.to_string().contains("fresh_caller"));
        let _ = seed;
    }

    #[test]
    #[serial_test::serial(env)]
    fn seeded_cas_conflict_preserves_same_owner_receiver_and_registry_through_bind_rollback() {
        let hermetic = HermeticTestEnv::enter("runtime-seeded-cas-winner");
        let workspace = runtime_workspace(&hermetic, "fresh");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let concurrent_writer =
            |_: &str, _: &PaneId, _: &str| -> Result<String, crate::leader::LeaderError> {
                let mut winner = crate::state::persist::load_runtime_state(&workspace)
                    .map_err(crate::leader::LeaderError::State)?;
                winner["teams"]["fresh"]["leader_receiver"]["pane_id"] = json!("%winner");
                crate::state::persist::save_runtime_state_with_receiver_authority(
                    &workspace, &winner, "fresh", None,
                )
                .map_err(crate::leader::LeaderError::State)?;
                let _ = crate::leader::registry::register_binding_from_state_best_effort(
                    &workspace,
                    Some("fresh"),
                    "concurrent",
                );
                Ok("writer-winner".to_string())
            };
        let target = caller_target(parent, None);
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash")
            .with_targets(vec![target]);
        let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
            transport: &transport,
            last_failure_reason: None,
            cas_conflict: false,
            applied_grant: None,
            registry_receipt: None,
            frozen_owner: None,
            frozen_receiver: None,
            nonce_writer: Some(&concurrent_writer),
        };
        assert!(
            !bind_fresh_quick_start_leader_with(&workspace, "fresh", Some(&seed), &mut ops)
                .unwrap()
        );
        assert!(ops.cas_conflict);
        assert_eq!(ops.last_failure_reason, Some("attach_cas_conflict"));
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            persisted
                .pointer("/teams/fresh/team_owner/pane_id")
                .and_then(serde_json::Value::as_str),
            Some("%1")
        );
        assert_eq!(
            persisted
                .pointer("/teams/fresh/leader_receiver/pane_id")
                .and_then(serde_json::Value::as_str),
            Some("%winner")
        );
        assert_eq!(
            persisted
                .pointer("/teams/fresh/team_owner/owner_epoch")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
        assert_eq!(
            persisted
                .pointer("/teams/fresh/leader_receiver/owner_epoch")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
        let registry_path = crate::leader::registry::registry_dir()
            .unwrap()
            .join(format!(
                "{}__fresh.json",
                crate::leader::registry::workspace_hash(&workspace)
            ));
        assert!(
            registry_path.exists(),
            "concurrent winner registry was removed"
        );
        let winner_entry: crate::leader::registry::LeaderRegistryEntry =
            serde_json::from_slice(&std::fs::read(registry_path).unwrap()).unwrap();
        assert_eq!(winner_entry.channel["pane_id"], json!("%winner"));
    }

    #[test]
    #[serial_test::serial(env)]
    fn runtime_socket_and_explicit_conflicts_refuse_without_command_fallback() {
        for (tag, endpoint, leader, scoped) in [
            ("socket", "/tmp/other.sock", None, "/tmp/tmux.sock"),
            ("scoped", "/tmp/tmux.sock", None, "/tmp/product.sock"),
            (
                // The explicit leader provider intentionally conflicts with the
                // caller provider; worker_env must reject this before command fallback.
                "leader",
                "/tmp/tmux.sock",
                Some("claude"),
                "/tmp/tmux.sock",
            ),
        ] {
            let hermetic = HermeticTestEnv::enter(&format!("runtime-conflict-{tag}"));
            let workspace = runtime_workspace(&hermetic, tag);
            let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
            let _pane = hermetic.with_env("TMUX_PANE", "%1");
            let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "codex");
            let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
            let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, endpoint);
            let _leader =
                leader.map(|value| hermetic.with_env("TEAM_AGENT_LEADER_PROVIDER", value));
            let transport = OfflineTransport::new()
                .with_tmux_endpoint(scoped)
                .with_pane_current_command("%1", "codex");
            let mut ops = RecordingRuntimeOps::new(&transport);
            assert!(
                !bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap(),
                "{tag} must refuse"
            );
            assert_eq!(ops.attach_calls, 0, "{tag}");
        }
    }

    #[test]
    fn pi_tool_category_is_transparently_accepted_by_compiler() {
        let root = std::env::temp_dir().join(format!(
            "ta-quick-start-pi-tools-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let team = root.join(".team/current");
        std::fs::create_dir_all(team.join("agents")).unwrap();
        std::fs::write(
            team.join("TEAM.md"),
            "---\nname: pi-tools\nprovider: pi\n---\n\nPi team.\n",
        )
        .unwrap();
        std::fs::write(
            team.join("agents/worker.md"),
            "---\nname: worker\nrole: Worker\nprovider: pi\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n  - fs_read\n  - provider_builtin\n---\n\nWorker.\n",
        )
        .unwrap();

        let spec = crate::compiler::compile_team(&team)
            .expect("tools metadata must be transparently accepted by the compiler");
        let worker = spec
            .get("agents")
            .and_then(Value::as_list)
            .and_then(|agents| {
                agents
                    .iter()
                    .find(|agent| agent.get("id").and_then(Value::as_str) == Some("worker"))
            })
            .expect("compiled spec must retain the worker role");
        assert!(
            worker.get("tools").is_none(),
            "tools metadata must not acquire runtime semantics"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn fresh_binding_persists_then_registers_then_requires_canonical_readback() {
        let workspace = workspace_with_provider("positive-pi", "pi");
        let mut ops = MockOps::with_provider("pi");
        assert!(bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(ops.attached_provider, Some(crate::provider::Provider::Pi));
        assert_eq!(ops.attach_calls, 1);
        assert_eq!(ops.register_calls, 1);
        assert_eq!(ops.readback_calls, 1);
        let state = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            state
                .get("teams")
                .and_then(serde_json::Value::as_object)
                .and_then(|teams| teams.get("fresh"))
                .and_then(|team| team.get("leader_receiver"))
                .and_then(|receiver| receiver.get("pane_id"))
                .and_then(serde_json::Value::as_str),
            Some("%42")
        );
        assert!(
            crate::event_log::EventLog::new(&workspace)
                .tail(0)
                .unwrap()
                .is_empty(),
            "successful bind must not emit a refusal event"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn runtime_valid_caller_binds_typed_pi_through_bash() {
        let hermetic = HermeticTestEnv::enter("runtime-valid-pi-bash");
        let workspace = runtime_workspace_with_provider(&hermetic, "fresh", "pi");
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "pi");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash");
        let mut ops = RecordingRuntimeOps::new(&transport);
        assert!(bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(ops.attached_provider, Some(crate::provider::Provider::Pi));
        assert_eq!(ops.attach_calls, 1);
    }

    #[test]
    #[serial_test::serial(env)]
    fn first_nonce_writer_is_product_generated_and_consumer_live() {
        let hermetic = HermeticTestEnv::enter("runtime-first-nonce-writer");
        let workspace = runtime_workspace_with_provider(&hermetic, "fresh", "pi");
        let parent = hermetic.root().join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "pi");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%1");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let seed = seeded_runtime_owner(&workspace);
        let mut state =
            crate::state::projection::resolve_runtime_team_scope(&workspace, Some("fresh"))
                .unwrap()
                .state;
        let expected_owner = state["team_owner"].clone();
        let expected_receiver = state["leader_receiver"].clone();
        let target = caller_target(parent.clone(), None);
        let event_log = crate::event_log::EventLog::new(&workspace);
        let (receiver, _) = crate::leader::attach_leader_to_state_with_target_and_controls(
            &workspace,
            &mut state,
            Some(&PaneId::new("%1")),
            crate::provider::Provider::Pi,
            &event_log,
            crate::leader::LeaseSource::QuickStart,
            true,
            Some(&target),
            Some(&expected_owner),
            Some(&expected_receiver),
            Some(&nonce_writer_winner),
        )
        .unwrap();
        let receiver = serde_json::to_value(receiver).unwrap();
        assert_eq!(receiver["binding_nonce"], json!("writer-winner"));
        let observed = caller_target(parent, Some("writer-winner"));
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_targets(vec![observed]);
        assert!(matches!(
            crate::messaging::resolve_live_leader_channel(&workspace, &receiver, &transport),
            crate::messaging::LeaderChannelResolution::Live(_)
        ));

        let workspace = runtime_workspace_with_provider(&hermetic, "writer-failure", "pi");
        let seed = seeded_runtime_owner(&workspace);
        let mut state =
            crate::state::projection::resolve_runtime_team_scope(&workspace, Some("fresh"))
                .unwrap()
                .state;
        let expected_owner = state["team_owner"].clone();
        let expected_receiver = state["leader_receiver"].clone();
        let target = caller_target(hermetic.root().join("parent"), None);
        let result = crate::leader::attach_leader_to_state_with_target_and_controls(
            &workspace,
            &mut state,
            Some(&PaneId::new("%1")),
            crate::provider::Provider::Pi,
            &crate::event_log::EventLog::new(&workspace),
            crate::leader::LeaseSource::QuickStart,
            true,
            Some(&target),
            Some(&expected_owner),
            Some(&expected_receiver),
            Some(&nonce_writer_failure),
        );
        assert!(result.is_err());
        let persisted = crate::state::persist::load_runtime_state(&workspace).unwrap();
        assert_eq!(
            persisted.pointer("/teams/fresh/leader_receiver/binding_nonce"),
            None
        );
        assert!(!persisted.to_string().contains("fresh_caller"));
        let _ = seed;
    }

    #[test]
    #[serial_test::serial(env)]
    fn runtime_invalid_caller_refuses_even_when_command_is_pi() {
        let hermetic = HermeticTestEnv::enter("runtime-invalid-command-pi");
        let workspace = runtime_workspace_with_provider(&hermetic, "fresh", "pi");
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _provider = hermetic.with_env(CALLER_PROVIDER_ENV, "pi");
        let _caller_pane = hermetic.with_env(CALLER_PANE_ENV, "%9");
        let _caller_endpoint = hermetic.with_env(CALLER_ENDPOINT_ENV, "/tmp/tmux.sock");
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "pi");
        let mut ops = RecordingRuntimeOps::new(&transport);
        assert!(!bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(ops.attach_calls, 0);
        assert_eq!(ops.attached_provider, None);
        assert_eq!(
            refusal_reason(&workspace),
            Some((
                "strict_provider".to_string(),
                "invalid_caller_tuple".to_string()
            ))
        );
    }

    // quick-start L2 (HF-1, #571): the owner and receiver written by a fresh
    // quick-start bind record how the leader's provider was decided.
    #[test]
    #[serial_test::serial(env)]
    fn fresh_quick_start_bind_records_provider_attribution_on_owner_and_receiver() {
        for (tag, command, explicit, expected) in [
            ("generic", "antigravity", None, "generic_external_cli"),
            ("adapted-command", "codex", None, "attributed"),
            ("explicit-env", "bash", Some("pi"), "attributed"),
        ] {
            let hermetic = HermeticTestEnv::enter(&format!("qs-attribution-{tag}"));
            let workspace = runtime_workspace_with_provider(&hermetic, tag, "pi");
            let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
            let _pane = hermetic.with_env("TMUX_PANE", "%1");
            let _explicit = explicit.map(|provider| hermetic.with_env("TEAM_AGENT_LEADER_PROVIDER", provider));
            let mut target = caller_target(workspace.clone(), Some("hf1-attribution-nonce"));
            target.current_command = Some(command.to_string());
            let transport = OfflineTransport::new()
                .with_tmux_endpoint("/tmp/tmux.sock")
                .with_pane_current_command("%1", command)
                .with_targets(vec![target]);
            let mut ops = RuntimeFreshQuickStartLeaderBindingOps {
                transport: &transport,
                last_failure_reason: None,
                cas_conflict: false,
                applied_grant: None,
                registry_receipt: None,
                frozen_owner: None,
                frozen_receiver: None,
                nonce_writer: None,
            };
            let ok = crate::transport_factory::with_leader_endpoint_transport(
                "/tmp/tmux.sock",
                transport.clone(),
                || bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops),
            )
            .unwrap();
            assert!(ok, "fixture: the {tag} quick-start bind succeeds: {:?}", ops.last_failure_reason);
            let state = crate::state::persist::load_runtime_state(&workspace).unwrap();
            for record in ["team_owner", "leader_receiver"] {
                let value = state
                    .pointer(&format!("/teams/fresh/{record}"))
                    .or_else(|| state.get(record))
                    .and_then(|value| value.get("provider_attribution"));
                assert_eq!(
                    value,
                    Some(&json!(expected)),
                    "quick-start L2 (#571): a leader bound from a `{command}` pane ({tag}) records provider_attribution {expected} in {record}"
                );
            }
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn runtime_absent_keeps_explicit_and_direct_paths() {
        let hermetic = HermeticTestEnv::enter("runtime-absent-compat");
        let workspace = runtime_workspace_with_provider(&hermetic, "explicit", "pi");
        let _tmux = hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0");
        let _pane = hermetic.with_env("TMUX_PANE", "%1");
        let _leader = hermetic.with_env("TEAM_AGENT_LEADER_PROVIDER", "pi");
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "bash");
        let mut ops = RecordingRuntimeOps::new(&transport);
        assert!(bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(ops.attached_provider, Some(crate::provider::Provider::Pi));

        let workspace = runtime_workspace_with_provider(&hermetic, "direct", "pi");
        drop(_leader);
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "pi");
        let mut ops = RecordingRuntimeOps::new(&transport);
        assert!(bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(ops.attached_provider, Some(crate::provider::Provider::Pi));

        // A live pane whose CLI has no native adapter (an external agent CLI, a
        // shell wrapper) leads through the generic dialect without any env.
        for command in ["antigravity", "bash"] {
            let workspace = runtime_workspace_with_provider(&hermetic, command, "pi");
            let transport = OfflineTransport::new()
                .with_tmux_endpoint("/tmp/tmux.sock")
                .with_pane_current_command("%1", command);
            let mut ops = RecordingRuntimeOps::new(&transport);
            assert!(bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
            assert_eq!(ops.attach_calls, 1);
            assert_eq!(
                ops.attached_provider,
                Some(crate::leader::provider_attribution::GENERIC_LEADER_PROVIDER)
            );
            assert_eq!(refusal_reason(&workspace), None);
        }

        // A mistyped explicit declaration is still refused, never replaced.
        let workspace = runtime_workspace_with_provider(&hermetic, "unknown-explicit", "pi");
        let _leader = hermetic.with_env("TEAM_AGENT_LEADER_PROVIDER", "no-such-provider");
        let transport = OfflineTransport::new()
            .with_tmux_endpoint("/tmp/tmux.sock")
            .with_pane_current_command("%1", "antigravity");
        let mut ops = RecordingRuntimeOps::new(&transport);
        assert!(!bind_fresh_quick_start_leader_with(&workspace, "fresh", None, &mut ops).unwrap());
        assert_eq!(ops.attach_calls, 0);
        assert_eq!(
            refusal_reason(&workspace),
            Some((
                "strict_provider".to_string(),
                "provider_unresolved".to_string()
            ))
        );
    }
}
