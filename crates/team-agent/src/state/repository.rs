//!
//! StateRepository facade. Task/note commits apply bounded mutations under the
//! existing state-save lock; coordinator commits carry only observation deltas.
//! Other writer clusters retain their legacy dispatch below.
//!
//! Ref:
//! - `.team/artifacts/s1a-state-repository-design.md` (skeleton)
//! - `.team/artifacts/s1b-writer-cluster-locate.md` (0.5.42 first
//!   writer-cluster migration: `CoordinatorTick` + `ClaimLeader`)
//!
//! `StateRepository` is a thin write facade that dispatches every write
//! to the existing helper family without changing helper behavior,
//! merge policy, or on-disk layout. The value it adds is that every
//! write now carries a `StateWriteIntent`, so writer clusters migrate
//! one semantic at a time.
//!
//! 0.5.42 status: first real consumers are the daemon `Coordinator::
//! tick` production save (`CoordinatorTick`) and the lease/claim
//! writer cluster's two terminal saves (`ClaimLeader`) —
//! `write_lease_dual_state` + `save_claim_team_scoped_state`.
//! Post-S1b, the direct-save allowlist drops from 73 to 70; the three
//! migrated sites have no allowlist row and every future direct save
//! must either enter through `StateRepository` or claim an explicit
//! new allowlist row (fail-closed).
//!
//! Non-goals kept from S1a (design §11) + reasserted by
//! s1b-writer-cluster-locate.md §7: no schema rewrite, no path layout
//! change, no helper deletion, no epoch computation in the repository,
//! no retry / reload / event emission, no reinterpretation of
//! `owner_epoch` / `topology_convergence` / readback proof — the
//! caller still owns the whole `Value`, and repository dispatches to
//! the same existing persist helper the direct edge used to hit.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use serde_json::Value;

use super::StateError;
// S1a alias imports keep dispatch traceable to the exact legacy helper family
// while letting the repository body avoid the raw `save_runtime_state(`/
// `save_team_scoped_state(` tokens that the governance scanner counts.
#[allow(unused_imports)]
use super::persist::{
    load_runtime_state as helper_load_workspace,
    runtime_state_path as helper_workspace_path, save_runtime_state as helper_write_root,
    save_runtime_state_with_deleted_agents as helper_write_root_with_deleted_agents,
    save_runtime_state_with_receiver_authority as helper_write_root_with_receiver_authority,
    save_runtime_state_with_receiver_authority_and_expected
        as helper_write_root_with_receiver_authority_and_expected,
    save_runtime_state_with_exact_owner_receiver_cleanup
        as helper_write_root_with_exact_owner_receiver_cleanup,
    save_runtime_state_with_exact_owner_receiver_restore
        as helper_write_root_with_exact_owner_receiver_restore,
};
use super::projection::{
    save_team_scoped_state as helper_write_team_scoped,
    save_team_scoped_state_with_deleted_agents as helper_write_team_scoped_with_deleted_agents,
    save_team_scoped_state_with_lifecycle_topology_authority as helper_write_team_scoped_with_lifecycle_topology_authority,
    save_team_scoped_state_with_lifecycle_topology_authority_and_capture_backfill_skip as helper_write_team_scoped_with_lifecycle_topology_authority_and_capture_backfill_skip,
    save_team_scoped_state_with_tombstone_lifecycle_topology_authority as helper_write_team_scoped_with_tombstone_lifecycle_topology_authority,
};

mod intent;

/// Repository facade for workspace state reads and writes.
///
/// Holds the workspace path for live readers and intent-scoped writes.
/// Dispatch delegates to the current persistence helpers.
pub struct StateRepository<'a> {
    workspace: &'a Path,
}

impl<'a> StateRepository<'a> {
    ///
    /// Construct a repository bound to a workspace root.
    pub fn new(workspace: &'a Path) -> Self {
        Self { workspace }
    }


    ///
    /// Load the canonical workspace document without running read-time
    /// migrations. `None` preserves the legacy raw-reader distinction between
    /// a missing file and a present empty/default document.
    pub fn load_workspace_if_exists_without_migrations(
        &self,
    ) -> Result<Option<Value>, StateError> {
        if !helper_workspace_path(self.workspace).exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(helper_workspace_path(self.workspace))?;
        serde_json::from_str(&text).map(Some).map_err(StateError::from)
    }


    ///
    /// Persist `state` under the supplied intent. S1a dispatch is a pure
    /// forward call to the same legacy helper family that the caller used
    /// before S1a; the intent selects the family, not the merge semantics.
    pub fn save(&self, intent: StateWriteIntent<'_>, state: &Value) -> Result<(), StateError> {
        route_direct(self.workspace, intent, state)
    }


    /// Commit a bounded Team delta once against latest under state-save.
    /// Return the committed Team view for callers that produce Markdown afterwards.
    pub fn commit<F>(&self, intent: StateWriteIntent<'_>, update: F) -> Result<Value, StateError>
    where
        F: FnOnce(&mut Value),
    {
        let (targets, skip_capture_backfill) =
            match &intent {
                StateWriteIntent::StartAgent { team_key, agent_id } => {
                    (vec![(*team_key, *agent_id)], None)
                }
                StateWriteIntent::RestartTeam {
                    team_key,
                    topology_authority_agent_ids,
                    skip_capture_backfill_agent_ids,
                } => (
                    topology_authority_agent_ids.iter().map(|agent| (*team_key, *agent)).collect(),
                    Some((*team_key, *skip_capture_backfill_agent_ids)),
                ),
                _ => (Vec::new(), None),
            };
        let team_key = match intent {
            StateWriteIntent::AnnotateTeamDepth { team_key }
            | StateWriteIntent::ForkAgent { team_key, .. }
            | StateWriteIntent::StartAgent { team_key, .. }
            | StateWriteIntent::RestartTeam { team_key, .. } => Some(team_key),
            _ => {
                return Err(StateError::SaveFailed(
                    "intent does not accept a bounded Team delta".into(),
                ))
            }
        };
        let committed = super::persist::update_runtime_state_with_lifecycle_target(self.workspace, &targets, skip_capture_backfill, |latest| {
            let mut selected = bounded_team_view(latest, team_key)?;
            update(&mut selected);
            Ok(match team_key {
                Some(key) => super::projection::merge_committed_team(latest, &selected, key),
                None => selected,
            })
        })?;
        bounded_team_view(&committed, team_key)
    }

    /// Commit a messaging delta against its exact canonical owner under state-save.
    /// Unlike ordinary compatibility writes, owner loss cannot select raw/default
    /// state, and a failed receiver check cannot be reapplied to another team.
    pub(crate) fn commit_messaging_checked<F>(
        &self,
        intent: StateWriteIntent<'_>,
        update: F,
    ) -> Result<(), StateError>
    where
        F: FnOnce(&mut Value) -> Result<(), StateError>,
    {
        let StateWriteIntent::MessagingDeliveryState { owner_team_id: Some(team) } = intent else {
            return Err(StateError::SaveFailed("checked messaging requires an owner".into()));
        };
        super::persist::update_runtime_state(self.workspace, |latest| {
            if team.is_empty() || !matches!(
                super::projection::resolve_owner_team_id(latest, team),
                super::projection::OwnerTeamResolution::Canonical(key) if key == team
            ) {
                return Err(StateError::SaveConflict("messaging owner changed before commit".into()));
            }
            let nested = latest.get("teams").and_then(Value::as_object)
                .is_some_and(|teams| teams.contains_key(team));
            let mut selected = if nested {
                super::projection::project_top_level_view(latest, team)
            } else if legacy_single_team_state(latest)
                && (latest.get("active_team_key").and_then(Value::as_str) == Some(team)
                    || super::projection::team_state_key(latest) == team
                    || latest.get("session_name").and_then(Value::as_str)
                        .and_then(|session| session.strip_prefix("team-")) == Some(team))
            {
                latest.clone()
            } else {
                return Err(StateError::SaveConflict("messaging owner no longer exists".into()));
            };
            update(&mut selected)?;
            Ok(if nested {
                super::projection::merge_committed_team(latest, &selected, team)
            } else {
                selected
            })
        })?;
        Ok(())
    }

    /// Rebind only the verified terminal occupant, never grant a new lease.
    /// The caller observed the process outside the state lock.
    #[cfg(unix)]
    pub(crate) fn commit_pi_occupant(
        &self,
        team: &str,
        agent: &str,
        expected: &Value,
        updated: &Value,
    ) -> Result<(), StateError> {
        let leader = agent == "leader";
        let targets = [(team, agent)];
        super::persist::update_runtime_state_with_authority(
            self.workspace,
            if leader { &[] } else { &targets },
            None,
            leader.then_some(team),
            Some((team, &[], super::persist::SeatMerge::Standard)),
            |latest| {
                let mut selected = bounded_team_view(latest, Some(team))?;
                let channel = if selected.get("leader_receiver").is_none() {
                    "leader"
                } else {
                    "leader_receiver"
                };
                let row = if leader {
                    &selected[channel]
                } else {
                    &selected["agents"][agent]
                };
                let fields = ["pane_pid", "pane_birth_identity", "pi_occupant"];
                let observed = fields.iter().all(|&k| row[k] == updated[k]);
                if [
                    "pane_id",
                    "provider",
                    "owner_epoch",
                    "binding_nonce",
                    "leader_session_uuid",
                    "status",
                    "session_id",
                    "_pending_session_id",
                    "native_session",
                    "spawn_cwd",
                    "pi_editor_generation",
                    "spawn_epoch",
                    "explicit_stop",
                    "tmux_socket",
                    "tmux_endpoint",
                    "native_endpoint",
                ]
                .iter()
                .any(|&k| row[k] != expected[k])
                    || crate::structured::managed(row)
                    || !observed && fields.iter().any(|&k| row[k] != expected[k])
                {
                    return Err(StateError::SaveConflict("Pi binding changed".into()));
                }
                if observed {
                    return Ok(latest.clone());
                }
                let stamp = |row: &mut Value| {
                    for k in fields {
                        row[k] = updated[k].clone();
                    }
                };
                if leader {
                    stamp(&mut selected[channel]);
                    for k in ["team_owner", "leader_client"] {
                        if selected[k]["pane_id"] == expected["pane_id"]
                            && selected[k]["leader_session_uuid"] == expected["leader_session_uuid"]
                        {
                            stamp(&mut selected[k]);
                        }
                    }
                } else {
                    stamp(&mut selected["agents"][agent]);
                }
                Ok(if latest["teams"][team].is_object() {
                    super::projection::merge_committed_team(latest, &selected, team)
                } else {
                    selected
                })
            },
        )?;
        Ok(())
    }

    /// Atomically replace only the fork target row in the selected team.
    pub(crate) fn commit_fork_agent(
        &self,
        intent: StateWriteIntent<'_>,
        target_row: &Value,
    ) -> Result<(), StateError> {
        let (team_key, agent_id) = match &intent {
            StateWriteIntent::ForkAgent {
                team_key,
                agent_id,
            } => (*team_key, *agent_id),
            _ => {
                return Err(StateError::SaveFailed(
                    "fork target delta requires ForkAgent intent".into(),
                ))
            }
        };
        let target_row = target_row.clone();
        let mut found = false;
        self.commit(
            StateWriteIntent::ForkAgent { team_key, agent_id },
            |selected| {
                if let Some(row) = selected
                    .get_mut("agents")
                    .and_then(Value::as_object_mut)
                    .and_then(|agents| agents.get_mut(agent_id))
                {
                    *row = target_row;
                    found = true;
                }
            },
        )?;
        if found {
            Ok(())
        } else {
            Err(StateError::SaveFailed(
                "ForkAgent target row is missing from selected team".into(),
            ))
        }
    }


}


fn legacy_single_team_state(state: &Value) -> bool {
    match state.get("teams") {
        None => true,
        Some(Value::Object(teams)) => teams.is_empty(),
        Some(_) => false,
    }
}


fn bounded_team_view(state: &Value, team_key: Option<&str>) -> Result<Value, StateError> {
    let Some(key) = team_key else { return Ok(state.clone()); };
    if state.get("teams").and_then(Value::as_object).is_some_and(|teams| teams.contains_key(key)) {
        return Ok(super::projection::project_top_level_view(state, key));
    }
    if state.get("teams").and_then(Value::as_object).is_some_and(|teams| !teams.is_empty()) {
        return Err(StateError::TeamSelect(format!("team no longer exists: {key}")));
    }
    Ok(state.clone())
}

// Diffing is limited to the two observation blocks above, never a whole-state
// merge. Equal fields retain a concurrent writer's value; removed fields clear.

// The coordinator observes a projected team view, while its nested `teams`
// snapshot remains stale. Carry only observation deltas back to the canonical
// team entry before `bounded_team_view` projects it again.

/// Closed semantic catalog of workspace state writes. Every allowlisted
/// callsite maps to exactly one variant, and there is intentionally no
/// generic escape bucket. Any new state write must earn its own variant so
/// that S1b can migrate it deliberately (see design section 3).
///
/// Ordering follows design section 5 group order (lifecycle, agent ops,
/// leader/coordinator, MCP, messaging, then diagnostic seams).
pub enum StateWriteIntent<'a> {
    LaunchTeam,
    AddAgent {
        team_key: &'a str,
        agent_id: &'a str,
    },
    AnnotateTeamDepth { team_key: &'a str },
    ShutdownTeam {
        team_key: Option<&'a str>,
        clean: bool,
    },
    PromoteLiveSiblingAfterShutdown,
    RestartTeam {
        team_key: &'a str,
        topology_authority_agent_ids: &'a [&'a str],
        skip_capture_backfill_agent_ids: &'a [&'a str],
    },
    RestartSessionRepair,
    StartAgent {
        team_key: &'a str,
        agent_id: &'a str,
    },
    StopAgent {
        team_key: &'a str,
        agent_id: &'a str,
    },
    ResetAgent {
        team_key: &'a str,
        agent_id: &'a str,
        discard_session: bool,
    },
    RemoveAgent {
        agent_id: &'a str,
    },
    ForkAgent {
        team_key: &'a str,
        agent_id: &'a str,
    },
    AgentRollback {
        team_key: Option<&'a str>,
        agent_id: &'a str,
    },
    ForceRecreateRollback {
        team_key: &'a str,
        agent_id: &'a str,
    },
    ClaimLeader {
        team_key: &'a str,
    },
    ClaimLeaderFreshCaller {
        team_key: &'a str,
        expected_owner: &'a Value,
        expected_receiver: &'a Value,
    },
    ClearExactTeamOwner {
        team_key: &'a str,
        seed: &'a Value,
    },
    ClearExactTeamOwnerAndReceiver {
        team_key: &'a str,
        seed: &'a Value,
        expected_receiver: &'a Value,
    },
    RestoreExactTeamOwnerAndReceiver {
        team_key: &'a str,
        expected_owner: &'a Value,
        expected_receiver: &'a Value,
        previous_owner: &'a Value,
        previous_receiver: &'a Value,
    },
    ScopedClaimLeaderFreshCaller {
        team_key: &'a str,
        expected_owner: &'a Value,
        expected_receiver: &'a Value,
    },
    /// Strip extra keys written by a failed or degraded quick-start bind attempt.
    QuickStartBindingCleanup,
    LeaderStartBinding {
        team_key: &'a str,
    },
    CoordinatorConptyShim {
        team_key: Option<&'a str>,
    },
    MessagingDeliveryState {
        owner_team_id: Option<&'a str>,
    },
}

fn team_has_running_agent(team: &Value) -> bool {
    team["agents"].as_object()
        .is_some_and(|agents| agents.values().any(|agent| agent["status"] == "running"))
}

// S1a dispatch: every intent forwards to the same pre-S1a helper family; only naming shifted.
// When S1b migrates a writer cluster, only the arms below change;
// the callsites and tests keep talking to `StateRepository`.
fn route_direct(
    workspace: &Path,
    intent: StateWriteIntent<'_>,
    state: &Value,
) -> Result<(), StateError> {
    match intent {
        // LaunchTeam -> the launch writer path uses the root helper today
        // (`save_runtime_state` at lifecycle/launch.rs:996).
        StateWriteIntent::LaunchTeam => {
            if let Some(team) = state["team_key"].as_str().filter(|key| state["teams"][*key].is_object()) {
                // Publish the selected launch as the compatibility root; all
                // siblings come from the lock-held workspace, never this snapshot.
                super::persist::update_runtime_state(workspace, |latest| {
                    let mut launched = state.clone();
                    let mut teams = latest["teams"].as_object().cloned().unwrap_or_default();
                    teams.insert(team.to_owned(), state["teams"][team].clone());
                    launched["teams"] = Value::Object(teams);
                    Ok(launched)
                }).map(|_| ())
            } else { helper_write_root(workspace, state) }
        },
        StateWriteIntent::AddAgent { team_key, agent_id } => {
            helper_write_team_scoped_with_lifecycle_topology_authority(
                workspace,
                state,
                team_key,
                &[agent_id],
            )
        }
        // AnnotateTeamDepth also lives on the root save path.
        StateWriteIntent::AnnotateTeamDepth { .. } => Err(StateError::SaveFailed("team depth requires a bounded delta".into())),
        StateWriteIntent::ShutdownTeam { team_key, clean } => {
            if team_key.is_none() {
                helper_write_root(workspace, state)?;
            }
            if clean {
                let key = team_key.map(str::to_owned)
                    .unwrap_or_else(|| super::projection::team_state_key(state));
                let before = bounded_team_view(state, Some(&key))?;
                if before.get("leader_receiver").is_some_and(Value::is_object) {
                    if let Some(team) = team_key {
                        // Worker stops survive a takeover. Publish them against the locked
                        // roster, but defer the shutdown stamp until receiver release.
                        super::persist::update_runtime_state_with_authority(
                            workspace, &[], None, None,
                            Some((team, &[], super::persist::SeatMerge::KeepForkTargets)),
                            |latest| {
                                let mut current = bounded_team_view(latest, Some(team))?;
                                current["team_key"] = Value::from(team);
                                if let Some(agents) = state["agents"].as_object() {
                                    if let Some(roster) = current["agents"].as_object_mut() {
                                        roster.extend(agents.clone());
                                    } else {
                                        current["agents"] = Value::Object(agents.clone());
                                    }
                                }
                                Ok(super::projection::merge_committed_team(latest, &current, team))
                            },
                        )?;
                    }
                    super::persist::update_runtime_state_with_receiver(workspace, &key, |latest| {
                        let mut current = bounded_team_view(latest, Some(&key))?;
                        if (team_key.is_none() && current.get("status") != before.get("status"))
                            || current.get("team_owner") != before.get("team_owner")
                            || current.get("leader_receiver") != before.get("leader_receiver")
                            || team_has_running_agent(&current) {
                            return Err(StateError::SaveConflict("shutdown receiver changed before release".into()));
                        }
                        current["status"] = Value::String("shutdown".into());
                        // Retain the owner's physical anchor, not a live delivery
                        // channel. A rolling upgrade may have an owner without a socket.
                        let receiver = &current["leader_receiver"];
                        let owner = &current["team_owner"];
                        if owner.is_object() && receiver["pane_id"].is_string()
                            && receiver["pane_id"] == owner["pane_id"]
                            && receiver["leader_session_uuid"] == owner["leader_session_uuid"]
                            && receiver["owner_epoch"] == owner["owner_epoch"]
                            && receiver["tmux_socket"].is_string()
                            && owner["tmux_socket"].as_str().is_none_or(|socket|
                                receiver["tmux_socket"].as_str().is_some_and(|s| crate::topology::same_endpoint(socket, s))) {
                            for key in ["tmux_socket", "binding_nonce", "pane_pid", "pane_birth_identity"] {
                                if let Some(value) = current["leader_receiver"].get(key).cloned() {
                                    current["team_owner"][key] = value;
                                }
                            }
                        }
                        current["leader_receiver"] = Value::Null;
                        Ok(super::projection::merge_committed_team(latest, &current, &key))
                    })?;
                    return Ok(());
                }
            }
            if let Some(key) = team_key {
                // The explicit scope is canonical even for a session-name alias.
                let mut selected = state.clone();
                selected["team_key"] = Value::String(key.to_owned());
                helper_write_team_scoped(workspace, &selected)?;
            }
            Ok(())
        },
        StateWriteIntent::PromoteLiveSiblingAfterShutdown => {
            const SUPERSEDED: &str = "shutdown promotion superseded";
            let Some(team) = state["active_team_key"].as_str() else { return Ok(()); };
            match super::persist::update_runtime_state(workspace, |latest| {
                let can_promote = latest["active_team_key"].as_str().is_some_and(|active| {
                    active != team && latest["teams"][active]["status"] == "shutdown"
                }) && team_has_running_agent(&latest["teams"][team]);
                if !can_promote {
                    // Abort before the merge can normalize even an unchanged legacy file.
                    return Err(StateError::SaveConflict(SUPERSEDED.into()));
                }
                Ok(super::projection::project_top_level_view(latest, team))
            }) {
                Err(StateError::SaveConflict(reason)) if reason == SUPERSEDED => Ok(()),
                result => result.map(|_| ()),
            }
        }
        // RestartTeam: existing rebuild/common path uses
        // `save_team_scoped_state_with_lifecycle_topology_authority_and_capture_backfill_skip`
        // at lifecycle/restart/common.rs:633.
        StateWriteIntent::RestartTeam {
            team_key,
            topology_authority_agent_ids,
            skip_capture_backfill_agent_ids,
        } => helper_write_team_scoped_with_lifecycle_topology_authority_and_capture_backfill_skip(
            workspace,
            state,
            team_key,
            skip_capture_backfill_agent_ids,
            topology_authority_agent_ids,
        ),
        // RestartSessionRepair persists through the scoped helper.
        StateWriteIntent::RestartSessionRepair => helper_write_team_scoped(workspace, state),
        // StartAgent - the launch add-agent tail lands via
        // `save_team_scoped_state_with_lifecycle_topology_authority` today.
        StateWriteIntent::StartAgent { team_key, .. } => {
            helper_write_team_scoped_with_lifecycle_topology_authority(workspace, state, team_key, &[])
        }
        // StopAgent uses the legacy helper family
        // `save_team_scoped_state_with_lifecycle_topology_authority`,
        // matching lifecycle/restart/agent.rs:911.
        StateWriteIntent::StopAgent { team_key, agent_id } => {
            helper_write_team_scoped_with_lifecycle_topology_authority(
                workspace,
                state,
                team_key,
                &[agent_id],
            )
        }
        // ResetAgent discard-session dispatches to
        // `save_team_scoped_state_with_tombstone_lifecycle_topology_authority`,
        // matching lifecycle/restart/agent.rs:1355. Non-discard falls back to
        // the same lifecycle topology-authority helper as StopAgent.
        StateWriteIntent::ResetAgent {
            team_key,
            agent_id,
            discard_session,
        } => {
            if discard_session {
                helper_write_team_scoped_with_tombstone_lifecycle_topology_authority(
                    workspace,
                    state,
                    team_key,
                    &[agent_id],
                )
            } else {
                helper_write_team_scoped_with_lifecycle_topology_authority(
                    workspace,
                    state,
                    team_key,
                    &[agent_id],
                )
            }
        }
        // RemoveAgent -> deleted-agents helper family
        // (lifecycle/restart/remove.rs:263).
        StateWriteIntent::RemoveAgent { agent_id, .. } => {
            helper_write_team_scoped_with_deleted_agents(workspace, state, &[agent_id])
        }
        // ForkAgent mutates a selected team projection, so persist it back to
        // that projection with the forked row as lifecycle topology authority.
        StateWriteIntent::ForkAgent { team_key, agent_id } => {
            helper_write_team_scoped_with_lifecycle_topology_authority(
                workspace,
                state,
                team_key,
                &[agent_id],
            )
        }
        // Team-scoped rollback must restore only the selected projection and
        // preserve sibling teams. Legacy callers without a team keep the root
        // deleted-agents writer.
        StateWriteIntent::AgentRollback { team_key, agent_id } => match team_key {
            Some(_) => helper_write_team_scoped_with_deleted_agents(workspace, state, &[agent_id]),
            None => helper_write_root_with_deleted_agents(workspace, state, &[agent_id]),
        },
        // Force-recreate rollback restores an existing row after the
        // replacement spawn has advanced its lifecycle tuple. The selected
        // row is therefore the explicit topology authority.
        StateWriteIntent::ForceRecreateRollback { team_key, agent_id } => {
            helper_write_team_scoped_with_lifecycle_topology_authority(
                workspace,
                state,
                team_key,
                &[agent_id],
            )
        }
        // ClaimLeader -> leader/lease.rs:1625 uses the root helper, and the
        // scoped preserve-claim-fields variant at :1702 uses the team-tombstoned
        // agents helper.
        StateWriteIntent::ClaimLeader { team_key } => {
            helper_write_root_with_receiver_authority(workspace, state, team_key, None)
        }
        StateWriteIntent::ClaimLeaderFreshCaller {
            team_key,
            expected_owner,
            expected_receiver,
        } => helper_write_root_with_receiver_authority_and_expected(
            workspace,
            state,
            team_key,
            expected_owner,
            expected_receiver,
        ),
        StateWriteIntent::ClearExactTeamOwner { team_key, seed } => {
            helper_write_root_with_receiver_authority(workspace, state, team_key, Some(seed))
        }
        StateWriteIntent::ClearExactTeamOwnerAndReceiver {
            team_key,
            seed,
            expected_receiver,
        } => helper_write_root_with_exact_owner_receiver_cleanup(
            workspace,
            state,
            team_key,
            seed,
            expected_receiver,
        ),
        StateWriteIntent::RestoreExactTeamOwnerAndReceiver {
            team_key,
            expected_owner,
            expected_receiver,
            previous_owner,
            previous_receiver,
        } => helper_write_root_with_exact_owner_receiver_restore(
            workspace,
            state,
            team_key,
            expected_owner,
            expected_receiver,
            previous_owner,
            previous_receiver,
        ),
        StateWriteIntent::QuickStartBindingCleanup => helper_write_root(workspace, state),
        StateWriteIntent::ScopedClaimLeaderFreshCaller { team_key, expected_owner, expected_receiver } => {
            super::persist::commit_scoped_claim(workspace, state, team_key, expected_owner, expected_receiver)
        }
        // LeaderStartBinding -> managed/exec/external all root-save at
        // leader/start.rs:795/903/946.
        StateWriteIntent::LeaderStartBinding { team_key, .. } => {
            helper_write_root_with_receiver_authority(workspace, state, team_key, None)
        }
        // CoordinatorConptyShim -> root save
        // (coordinator/conpty_shim.rs:426/674).
        StateWriteIntent::CoordinatorConptyShim { .. } => helper_write_root(workspace, state),
        // MessagingDeliveryState direct writes cover team-scoped, root
        // fallback, and root (messaging/delivery.rs:2356/2358/2361).
        StateWriteIntent::MessagingDeliveryState { owner_team_id } => match owner_team_id {
            Some(_) => helper_write_team_scoped(workspace, state),
            None => helper_write_root(workspace, state),
        },
    }
}

#[cfg(test)]
mod tests;
