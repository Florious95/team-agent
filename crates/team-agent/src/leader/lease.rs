//!
//! leader::lease — attach / claim / autobind 统一 CAS 路径 + claim_lease_no_incident
//! + 双写 / 分叉检测。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model::enums::PaneLiveness;
use crate::model::ids::TeamKey;
use crate::provider::Provider;
use crate::state::owner_gate::PaneLivenessProbe;
use crate::transport::{PaneId, PaneInfo, Transport};

use super::helpers::{get_path_str, get_path_u64, now_ts, parse_provider};
use super::owner_bind::leader_identity_context;
use super::{
    ClaimedVia, Discovery, LeaderError, LeaderReceiver, LeaseReason, LeaseResult,
    LeaseSource, LeaseStatus, OwnerEpoch, ProviderAttribution, ReceiverMode, ReceiverStatus, TeamOwner,
};

// ── leader::lease — attach / claim / takeover / autobind / readopt 统一 CAS 路径 ──

#[derive(Debug, Clone)]
pub(crate) struct AppliedLeaderGrant {
    pub(crate) owner: Value,
    pub(crate) receiver: Value,
}


#[derive(Debug)]
pub(crate) struct AttachLeaderError {
    source: LeaderError,
    applied_grant: Option<AppliedLeaderGrant>,
}

impl AttachLeaderError {
    fn with_applied(source: LeaderError, applied_grant: Option<AppliedLeaderGrant>) -> Self {
        Self {
            source,
            applied_grant,
        }
    }

    pub(crate) fn into_parts(self) -> (LeaderError, Option<AppliedLeaderGrant>) {
        (self.source, self.applied_grant)
    }

}

impl From<LeaderError> for AttachLeaderError {
    fn from(source: LeaderError) -> Self {
        Self::with_applied(source, None)
    }
}

#[cfg(test)]
pub fn attach_app_server_leader(
    workspace: &Path,
    team: Option<&str>,
    socket: &str,
    thread_id: &str,
) -> Result<Value, Box<LeaderError>> {
    attach_app_server_leader_with_confirm(workspace, team, socket, thread_id, false).map_err(Box::new)
}

/// Explicit app-server leader binding. Validates the supplied socket/thread tuple
/// before writing the typed physical-channel anchor through the lease primitive.
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn attach_app_server_leader_with_confirm(
    workspace: &Path,
    team: Option<&str>,
    socket: &str,
    thread_id: &str,
    confirm: bool,
) -> Result<Value, LeaderError> {
    let binding = crate::codex_app_server::attach_probe(socket, thread_id)
        .map_err(|error| LeaderError::Validation(error.to_string()))?;
    let event_log = crate::event_log::EventLog::new(workspace);
    let scoped_team = team.filter(|value| !value.is_empty());
    let selected = crate::state::persist::resolve_claim_scope(workspace, scoped_team)?;
    let team_key = selected.canonical_team_key;
    let mut state = selected.state;
    let prior_owner = state["team_owner"].clone();
    let prior_receiver = state["leader_receiver"].clone();
    if !confirm {
        let live = if prior_owner["transport_kind"] == "codex_app_server"
            || crate::codex_app_server::receiver_is_app_server(&prior_receiver)
        {
            let old = &prior_receiver["app_server"];
            match (old["socket"].as_str(), old["thread_id"].as_str()) {
                (Some(s), Some(t)) if s == socket && t == thread_id => true,
                (Some(s), Some(t)) => crate::codex_app_server::recorded_thread_may_be_live(s, t),
                _ => true, // Unknown liveness cannot authorize replacement.
            }
        } else {
            observed_bound_leader_live_with_budget(&state, crate::tmux_backend::COMMAND_TIMEOUT)?.unwrap_or(true)
        };
        if live {
            return Ok(json!({
                "ok": false, "status": "refused", "reason": "force_confirm_required",
                "action": "rerun with --confirm to take over the live leader pane",
                "team": team_key, "owner_epoch": current_owner_epoch(&state).0,
                "bound_pane_id": bound_pane(&state),
                "team_owner": prior_owner, "leader_receiver": prior_receiver,
            }));
        }
    }
    if !state.is_object() { state = json!({}); }
    state["active_team_key"] = json!(team_key);
    let next_epoch = OwnerEpoch(current_owner_epoch(&state).0.saturating_add(1));
    let receiver = app_server_receiver_value(&binding, next_epoch);
    let owner = app_server_owner_value(next_epoch);
    let record = crate::state::ownership::OwnershipWrite::new()
        .with_leader_receiver(receiver.clone())
        .with_team_owner(owner.clone())
        .with_owner_epoch(next_epoch.0);
    crate::state::ownership::write_owner(&mut state, &team_key, record);
    write_claim_state(workspace, &state, scoped_team.map(|_| team_key.as_str()), Some(&team_key),
        Some((&prior_owner, &prior_receiver)))?;
    event_log.write(
        super::LeaderEvent::ReceiverAttached.name(),
        json!({
            "transport_kind": "codex_app_server",
            "thread_id": binding.thread_id,
            "owner_epoch": next_epoch.0,
            "team": team_key,
        }),
    )?;
    Ok(json!({
        "ok": true,
        "status": "claimed",
        "team": team_key,
        "owner_epoch": next_epoch.0,
        "leader_receiver": receiver,
        "team_owner": owner,
    }))
}




fn tmux_backend_for_endpoint(endpoint: &str) -> crate::tmux_backend::TmuxBackend {
    // Phase 1d Batch 6: factory tmux channel helpers for grep-visibility.
    // Same tmux-only semantics as before.
    if endpoint.is_empty() || endpoint == "default" {
        crate::transport_factory::tmux_default_transport()
    } else {
        crate::transport_factory::tmux_endpoint_transport(endpoint)
    }
}

fn state_recorded_tmux_endpoints(state: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    push_state_tmux_endpoints(state, &mut out);
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for team_state in teams.values() {
            push_state_tmux_endpoints(team_state, &mut out);
        }
    }
    out
}

fn push_state_tmux_endpoints(state: &Value, out: &mut BTreeSet<String>) {
    for key in ["tmux_socket", "tmux_endpoint"] {
        if let Some(endpoint) = state
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            out.insert(endpoint.to_string());
        }
    }
    for key in ["team_owner", "leader_receiver"] {
        if let Some(endpoint) = state
            .get(key)
            .and_then(|value| value.get("tmux_socket"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            out.insert(endpoint.to_string());
        }
    }
}

fn state_records_pane_endpoint(state: &Value, pane_id: &str, endpoint: &str) -> bool {
    let record_matches = |record: &Value| {
        record.get("pane_id").and_then(Value::as_str) == Some(pane_id)
            && record
                .get("tmux_socket")
                .and_then(Value::as_str)
                .is_some_and(|recorded| tmux_endpoints_match(recorded, endpoint))
    };
    ["team_owner", "leader_receiver"]
        .iter()
        .any(|key| state.get(*key).is_some_and(record_matches))
        || state
            .get("teams")
            .and_then(Value::as_object)
            .is_some_and(|teams| {
                teams.values().any(|team| {
                    ["team_owner", "leader_receiver"]
                        .iter()
                        .any(|key| team.get(*key).is_some_and(record_matches))
                })
            })
}


pub(crate) type NonceWriter<'a> = dyn Fn(&str, &PaneId, &str) -> Result<String, LeaderError> + 'a;

#[allow(clippy::too_many_arguments)]
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn attach_leader_to_state_with_target_and_controls(
    workspace: &Path,
    state: &mut Value,
    pane: Option<&PaneId>,
    provider: Provider,
    event_log: &crate::event_log::EventLog,
    source: LeaseSource,
    require_current: bool,
    caller_target: Option<&PaneInfo>,
    expected_owner: Option<&Value>,
    expected_receiver: Option<&Value>,
    nonce_writer: Option<&NonceWriter<'_>>,
) -> Result<(LeaderReceiver, AppliedLeaderGrant), AttachLeaderError> {
    if expected_owner.is_some() != expected_receiver.is_some() {
        return Err(AttachLeaderError::from(LeaderError::Validation(
            "fresh caller CAS requires both expected owner and receiver".to_string(),
        )));
    }
    let pane_id = pane
        .cloned()
        .ok_or_else(|| LeaderError::Validation("tmux pane not found".to_string()))?;
    let non_empty_pane_id = NonEmptyPaneId::try_from_pane(&pane_id)?;
    let identity = leader_identity_context(workspace, Some(&canonical_owner_write_key(state)), Some(state))?;
    let epoch = current_owner_epoch(state);
    let has_owner = state.get("team_owner").is_some();
    let binding_epoch = if has_owner {
        epoch
    } else {
        OwnerEpoch(epoch.0.saturating_add(1))
    };
    let mut receiver = make_receiver(
        provider,
        &non_empty_pane_id,
        &identity.leader_session_uuid,
        binding_epoch,
        Discovery::EnvPane,
        None,
    );
    if matches!(source, LeaseSource::QuickStart) {
        let target = caller_target
            .filter(|target| crate::state::caller::owns_process(target))
            .ok_or_else(|| LeaderError::Validation(crate::state::caller::CONFLICT.into()))?;
        let caller = crate::lifecycle::launch::resolve_fresh_caller(workspace, target)
            .map_err(|reason| LeaderError::Validation(reason.into()))?;
        let (observed_provider, attribution) = caller.launch_provider();
        if observed_provider != provider {
            return Err(LeaderError::Validation(crate::state::caller::CONFLICT.into()).into());
        }
        receiver
            .pane_current_command
            .clone_from(&target.current_command);
        receiver.provider_attribution = Some(attribution);
    }
    authorize_fresh_caller_receiver(
        workspace,
        &mut receiver,
        &non_empty_pane_id,
        source,
        require_current,
        caller_target,
        nonce_writer,
    )?;
    let key = canonical_owner_write_key(state);
    let mut receiver_value = tmux_receiver_value(&receiver)?;
    if let (Some(target), Some(row)) = (caller_target, receiver_value.as_object_mut()) {
        crate::lifecycle::carrier::record(row, target.pane_pid);
    }
    #[cfg(unix)]
    if matches!(source, LeaseSource::QuickStart) {
        let _ = crate::direct_delivery::pi_pane::stamp_caller(&mut receiver_value);
    }
    let mut write =
        crate::state::ownership::OwnershipWrite::new().with_leader_receiver(receiver_value);
    if !has_owner || receiver.provider_attribution.is_some() {
        let mut owner = if has_owner {
            state["team_owner"].clone()
        } else {
            write = write.with_owner_epoch(binding_epoch.0);
            serde_json::to_value(make_owner(provider, &non_empty_pane_id, &identity, binding_epoch))
                .map_err(LeaderError::from)?
        };
        if let Some(attribution) = receiver.provider_attribution {
            owner["provider"] = json!(provider);
            owner["provider_attribution"] = json!(attribution);
            owner["tmux_socket"] = json!(receiver.tmux_socket);
            owner["binding_nonce"] = json!(receiver.binding_nonce);
            if let (Some(target), Some(row)) = (caller_target, owner.as_object_mut()) {
                crate::lifecycle::carrier::record(row, target.pane_pid);
            }
            state["team_owner"] = owner.clone();
        }
        write = write.with_team_owner(owner);
    }
    crate::state::ownership::write_owner(state, &key, write);
    #[cfg(unix)]
    if let Some(target) = caller_target.filter(|_| matches!(source, LeaseSource::QuickStart)) {
        crate::structured::nested::bind(workspace, state, &key, target)
            .map_err(LeaderError::Validation)?;
    }
    // Freeze the exact CAS payload, including any inherited worker channel.
    let row = &state["teams"][&key];
    let grant = AppliedLeaderGrant {
        owner: row
            .get("team_owner")
            .unwrap_or(&state["team_owner"])
            .clone(),
        receiver: row["leader_receiver"].clone(),
    };
    if let (Some(expected_owner), Some(expected_receiver)) = (expected_owner, expected_receiver) {
        // Fresh quick-start owns rollback and publishes its registry entry only
        // after post-save work succeeds, retaining the exact write receipt.
        commit_binding(workspace, state,
            crate::state::repository::StateWriteIntent::ClaimLeaderFreshCaller {
                team_key: &key, expected_owner, expected_receiver,
            })?;
    } else {
        write_lease_dual_state(workspace, state)?;
    }

    if let Err(error) = event_log.write(
        super::LeaderEvent::ReceiverAttached.name(),
        json!({"pane_id": pane_id.as_str(), "owner_epoch": binding_epoch.0}),
    ) {
        return Err(AttachLeaderError::with_applied(error.into(), Some(grant)));
    }
    Ok((receiver, grant))
}

/// `claim_leader`(card §45;`__init__.py:744`)。`team-agent claim-leader` 入口。
/// 有 ambiguous incident → 多候选 broadcast-claim 流;否则 `claim_lease_no_incident` 直接 acquire/CAS。
/// 持 `LEADER_OWNERSHIP_LOCK`。
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub fn claim_leader(
    workspace: &Path,
    team: Option<&str>,
    confirm: bool,
) -> Result<LeaseResult, LeaderError> {
    claim_from_terminal(workspace, team, confirm, None)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn claim_from_terminal(
    workspace: &Path,
    team: Option<&str>,
    confirm: bool,
    pi_pair: Option<&Value>,
) -> Result<LeaseResult, LeaderError> {
    let caller = std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane| !pane.is_empty())
        .unwrap_or_default();
    let raw_state = crate::state::persist::load_runtime_state_without_migrations(workspace)?;
    let event_log = crate::event_log::EventLog::new(workspace);
    let active_team = crate::messaging::leader_receiver::active_team_key(workspace, &raw_state);
    let default_team = canonical_owner_write_key(&raw_state);
    let requested_team = team.filter(|key| !key.is_empty()).unwrap_or(&default_team);
    let teams = raw_state.get("teams").and_then(Value::as_object);
    let allocate = team.filter(|key| !key.is_empty()).is_none()
        && teams.and_then(|rows| rows.get(requested_team))
            .and_then(|entry| entry["status"].as_str())
            .is_some_and(crate::state::projection::team_status_is_terminal);
    let (team_id, allocated_uuid) = if allocate {
        let (key, uuid) = super::start::allocate_leader_identity(teams, None)?;
        (key, Some(uuid))
    } else {
        (TeamKey::new(requested_team.to_owned()), None)
    };
    let targets = claim_leader_targets(workspace, &raw_state);
    let caller_candidate =
        select_claim_authority(workspace, &raw_state, &targets, &caller);
    let caller_pane_info = caller_candidate.map(|target| &target.info);
    let observed_endpoint = caller_candidate.and_then(|candidate| {
        authoritative_observed_endpoint(workspace, &raw_state, &targets, candidate)
    });
    let claim_state = if allocate { &Value::Null } else {
        teams.and_then(|rows| rows.get(team_id.as_str())).unwrap_or(&raw_state)
    };
    // Keep legacy worker rows visible even when a projected seat manifest is absent.
    if let Some(worker) = observed_endpoint.as_deref().zip(caller_pane_info)
        .and_then(|(endpoint, observed)| crate::topology::active_worker_on_endpoint(claim_state, endpoint, observed)) {
        emit_lease_refusal(&event_log, LeaseReason::CallerNotLeaderShaped, claim_state,
            bound_pane(claim_state).as_deref(), Some(&caller), &team_id)?;
        return Ok(refused(LeaseReason::CallerNotLeaderShaped,
            &format!("pane {caller} is registered as active worker {worker}; use the actual leader pane"),
            None, bound_pane(claim_state).map(PaneId::new)));
    }
    let mut caller_target = caller_candidate.map(|target| {
        // Actual callers may be in inactive/background windows. A registered
        // leader can retain its known provider through a shell wrapper.

        let (provider, attribution) = if let Some(provider) = super::attribute_pane_provider(&target.info) {
            (provider, ProviderAttribution::Attributed)
        } else {
            let record = &claim_state["leader_receiver"];
            let same_binding = record["pane_id"].as_str() == Some(caller.as_str())
                && record["tmux_socket"].as_str().zip(observed_endpoint.as_deref())
                    .is_some_and(|(bound, endpoint)| tmux_endpoints_match(bound, endpoint))
                && same_receiver_instance(record, &target.info);
            let retained_owner = observed_endpoint.as_deref().is_some_and(|endpoint|
                retained_owner_session(claim_state, endpoint, &target.info).is_some());
            let prior = [&claim_state["leader_receiver"], &claim_state["team_owner"]]
                .into_iter().find(|record| record.get("provider").is_some())
                .filter(|_| same_binding || retained_owner);
            let provider = prior.and_then(|record| parse_provider(record["provider"].as_str()?))
                .unwrap_or(super::GENERIC_LEADER_PROVIDER);
            let attribution = if prior.is_some_and(|record| record["provider_attribution"] == "attributed") {
                ProviderAttribution::Attributed
            } else {
                ProviderAttribution::GenericExternalCli
            };
            (provider, attribution)
        };
        let mut claim_target = claim_target_with_provider(&target.info, provider);
        claim_target.attribution = attribution;
        if let Some(uuid) = &allocated_uuid {
            claim_target.leader_session_uuid = Some(uuid.clone());
        }
        claim_target.endpoint.clone_from(&observed_endpoint);
        claim_target
    });
    if caller_target.is_none() {
        let reason = if caller.is_empty() { LeaseReason::NotInTmuxPane }
            else { LeaseReason::CallerPaneNotLive };
        emit_lease_refusal(&event_log, reason, claim_state,
            bound_pane(claim_state).as_deref(), Some(&caller), &team_id)?;
        return Ok(refused(reason, "run claim-leader from the actual leader's live tmux pane",
            None, bound_pane(claim_state).map(PaneId::new)));
    }
    if let (Some(candidate), Some(target)) = (caller_candidate, caller_target.as_mut()) {
        // Every explicit claim stamps the observed pane lifetime, including
        // same-workspace claims; a socket/pane pair alone can be recycled.
        if candidate.info.current_path.is_some() {
            let endpoint = target.endpoint.as_deref().ok_or_else(|| {
                LeaderError::Validation(
                    "explicit cross-workspace claim requires a canonical tmux endpoint".to_string(),
                )
            })?;
            if !Path::new(endpoint).is_absolute() {
                return Err(LeaderError::Validation(
                    "explicit cross-workspace claim requires an absolute tmux endpoint".to_string(),
                ));
            }
            // A live pane nonce identifies the pane instance, not this team's
            // claim. Preserve it so another child team remains authorized.
            let nonce = pane_binding_nonce_for_claim(
                workspace,
                endpoint,
                &candidate.info.pane_id,
                candidate
                    .info
                    .leader_env
                    .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                    .map(String::as_str),
            );
            target.scope_authority = Some("explicit_claim".to_string());
            target.authorized_team_workspace = Some(canonical_workspace(workspace));
            target.binding_nonce = Some(nonce);
        }
    }
    let new_pair = pi_pair.is_some() && teams.is_none_or(|rows| !rows.contains_key(team_id.as_str()));
    let scoped_team = (allocate || new_pair || team_id.as_str() == active_team
        || teams.is_some_and(|rows| rows.contains_key(team_id.as_str()))).then_some(team_id.as_str());
    let mut state = if allocate || new_pair {
        json!({"team_key": team_id, "active_team_key": team_id, "workspace": workspace,
               "agents": {}, "teams": teams.cloned().unwrap_or_default()})
    } else if let Some(team) = scoped_team {
        if raw_state
            .get("teams")
            .and_then(|teams| teams.get(team))
            .is_some()
        {
            crate::state::persist::select_claim_state(workspace, team)?
        } else {
            crate::state::projection::project_top_level_view(&raw_state, team)
        }
    } else {
        raw_state
    };
    if let Some(metadata) = pi_pair {
        let target = caller_target.as_mut().ok_or_else(|| LeaderError::Validation("Pi pane not found".into()))?;
        if metadata["pane_pid"] != json!(caller_pane_info.and_then(|p| p.pane_pid))
            || metadata["pi_occupant"]["pane"] != caller
            || !target.endpoint.as_deref().zip(metadata["pi_occupant"]["socket"].as_str())
                .is_some_and(|(a, b)| tmux_endpoints_match(a, b)) {
            return Err(LeaderError::Validation("Pi pane changed".into()));
        }
        target.provider = Provider::Pi;
        target.attribution = ProviderAttribution::Attributed;
    }
    let liveness = AnyPaneLiveness::from_claim_targets(&targets);
    let mut result = claim_lease_no_incident_with_target(
        workspace,
        &mut state,
        Some(team_id.as_str()),
        &team_id,
        &PaneId::new(caller),
        confirm,
        &event_log,
        &liveness,
        caller_target.as_mut(),
        caller_pane_info,
        scoped_team.map(|_| team_id.as_str()),
        pi_pair,
        None,
    )?;
    if allocate && result.ok { result.resolved_team = Some(team_id); }
    Ok(result)
}

#[derive(Debug)]
pub(crate) struct InceptionRegistryPublication {
    receipt: super::registry::RegistryWriteReceipt,
    previous: Option<Vec<u8>>,
}

impl InceptionRegistryPublication {
    #[cfg(unix)]
    pub(crate) fn current_entry(&self) -> Option<super::registry::LeaderRegistryEntry> {
        let bytes = std::fs::read(&self.receipt.path).ok()?;
        if bytes != self.receipt.bytes {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    #[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
    pub(crate) fn restore(&self) -> Result<super::registry::RegistryRollback, LeaderError> {
        super::registry::restore_entry_if_current_matches(&self.receipt, self.previous.as_deref())
            .map_err(|error| LeaderError::Start(format!("leader registry rollback failed: {error}")))
    }
}

/// Automatic inception uses the same non-forcing, worker-fenced claim path.
/// A different live leader is preserved; only explicit claim --confirm preempts.
#[allow(clippy::too_many_arguments)]
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn incept_launched_leader(
    workspace: &Path,
    identity: &super::LeaderIdentity,
    provider: Provider,
    observed: &PaneInfo,
    endpoint: &str,
    metadata: &Value,
    external: bool,
    mode: super::LeaderStartMode,
) -> Result<Option<InceptionRegistryPublication>, LeaderError> {
    let raw = crate::state::persist::load_runtime_state_without_migrations(workspace)?;
    if !raw.is_object() {
        return Err(LeaderError::Start("runtime state must be a JSON object".into()));
    }
    let team = identity.team_id.as_str();
    let mut state = if raw.get("teams").and_then(|teams| teams.get(team)).is_some() {
        crate::state::projection::project_top_level_view(&raw, team)
    } else if raw.get("teams").and_then(Value::as_object).is_some_and(|teams| !teams.is_empty()) {
        // A second leader starts an empty canonical team. Never adopt the active
        // sibling's workers, source, or binding just because it is at root.
        json!({"team_key":team,"workspace":workspace,"agents":{},"teams":raw["teams"]})
    } else { raw };
    let reentry = get_path_str(&state, &["leader_receiver", "pane_id"]).as_deref() == Some(observed.pane_id.as_str())
        && state_records_pane_endpoint(&state, observed.pane_id.as_str(), endpoint);
    state["team_key"] = json!(team);
    state["active_team_key"] = json!(team);
    state["is_external_leader"] = json!(external);
    state["leader_client"] = json!({
        "diagnostic_only": true,
        "attach_mode": if mode == super::LeaderStartMode::ExecProvider { "exec-provider" } else { "managed" },
        "reentry": reentry,
        "tmux_socket": endpoint, "pane_id": observed.pane_id,
        "leader_session_uuid": identity.leader_session_uuid,
    });
    if let Some(client) = state["leader_client"].as_object_mut() {
        crate::lifecycle::carrier::record(client, observed.pane_pid);
    }
    let mut target = LeaderClaimTarget {
        provider,
        attribution: ProviderAttribution::Attributed,
        leader_session_uuid: Some(identity.leader_session_uuid.clone()),
        pane_info: Some(observed.clone()),
        endpoint: Some(endpoint.to_string()),
        scope_authority: None,
        authorized_team_workspace: None,
        binding_nonce: None,
    };
    let liveness = AnyPaneLiveness {
        live_panes: [observed.pane_id.as_str().to_string()].into_iter().collect(),
    };
    let previous = match super::registry::registry_dir() {
        Some(dir) => match std::fs::read(dir.join(format!("{}__{team}.json", super::registry::workspace_hash(workspace)))) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(LeaderError::Start(format!("cannot snapshot leader registry: {error}"))),
        },
        None => None,
    };
    let mut receipt = None;
    let result = claim_lease_no_incident_with_target(
        workspace, &mut state, Some(team), &identity.team_id, &observed.pane_id,
        false, &crate::event_log::EventLog::new(workspace), &liveness,
        Some(&mut target), Some(observed), Some(team), Some(metadata), Some(&mut receipt),
    );
    #[cfg(unix)]
    if crate::structured::managed(metadata) {
        // A concurrent claim can win between the state CAS and registration.
        // Its index receipt is never ours to restore.
        if let Some(receipt) = &receipt {
            let entry: super::registry::LeaderRegistryEntry =
                serde_json::from_slice(&receipt.bytes)?;
            if !super::start::rpc::matches_entry(&entry, &state["teams"][team]["leader_receiver"]) {
                return Err(LeaderError::Start("Pi RPC publication superseded".into()));
            }
        }
    }
    let publication = receipt.map(|receipt| InceptionRegistryPublication { receipt, previous });
    let result = result.and_then(|result| {
        if result.ok || (identity.leader_session_uuid_source != super::LeaderSessionUuidSource::Generated
            && matches!(result.reason, Some(LeaseReason::PreviousOwnerAliveRefused | LeaseReason::ForceConfirmRequired))) {
            Ok(())
        } else {
            Err(LeaderError::Start(format!("leader inception refused: {:?}", result.reason)))
        }
    });
    if let Err(error) = result {
        if let Some(publication) = &publication { publication.restore()?; }
        return Err(error);
    }
    Ok(publication)
}

/// `_claim_lease_no_incident`(`__init__.py:598`)。Gap 39 统一 lease:无 ambiguous incident →
/// 直接 acquire/CAS against live evidence。precheck epoch + caller 资格门 + confirm 门 +
/// **锁内 revalidate(TOCTOU C3/C15)** + 双写 + 审计。
#[allow(clippy::too_many_arguments)]
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn claim_lease_no_incident(
    workspace: &Path,
    state: &mut Value,
    team: Option<&str>,
    team_id: &TeamKey,
    caller_pane: &PaneId,
    confirm: bool,
    event_log: &crate::event_log::EventLog,
    liveness: &dyn crate::state::owner_gate::PaneLivenessProbe,
) -> Result<LeaseResult, LeaderError> {
    let requested_team = team.filter(|team| !team.is_empty());
    let mut scoped_team = None;
    if let Some(team) = requested_team {
        let active_team = crate::messaging::leader_receiver::active_team_key(workspace, state);
        if team == active_team
            || state.get("teams").and_then(|teams| teams.get(team)).is_some()
        {
            *state = crate::state::projection::project_top_level_view(state, team);
            scoped_team = Some(team);
        }
    }
    claim_lease_no_incident_with_target(
        workspace,
        state,
        team,
        team_id,
        caller_pane,
        confirm,
        event_log,
        liveness,
        None,
        None,
        scoped_team,
        None,
        None,
    )
}

struct NonEmptyPaneId(PaneId);

impl NonEmptyPaneId {
    #[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
    fn try_from_pane(pane: &PaneId) -> Result<Self, LeaderError> {
        if pane.as_str().trim().is_empty() {
            return Err(LeaderError::Validation(
                "leader pane id is empty".to_string(),
            ));
        }
        Ok(Self(pane.clone()))
    }

    fn as_pane_id(&self) -> &PaneId {
        &self.0
    }
}

#[allow(clippy::too_many_arguments)]
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn claim_lease_no_incident_with_target(
    workspace: &Path,
    state: &mut Value,
    team: Option<&str>,
    team_id: &TeamKey,
    caller_pane: &PaneId,
    confirm: bool,
    event_log: &crate::event_log::EventLog,
    liveness: &dyn crate::state::owner_gate::PaneLivenessProbe,
    mut caller_target: Option<&mut LeaderClaimTarget>,
    caller_pane_info: Option<&PaneInfo>,
    scoped_team: Option<&str>,
    launch_metadata: Option<&Value>,
    mut registry_receipt: Option<&mut Option<super::registry::RegistryWriteReceipt>>,
) -> Result<LeaseResult, LeaderError> {
    let pre_epoch = current_owner_epoch(state);
    let expected_owner = state.get("team_owner").cloned().unwrap_or(Value::Null);
    let expected_receiver = state.get("leader_receiver").cloned().unwrap_or(Value::Null);
    let expected = caller_target
        .is_some()
        .then_some((&expected_owner, &expected_receiver));
    let publish = |state: &mut Value| {
        apply_launch_metadata(state, team_id.as_str(), launch_metadata);
        #[cfg(unix)]
        if let Some(pane) = caller_pane_info.filter(|_| launch_metadata.is_none()) {
            crate::structured::nested::bind(workspace, state, team_id.as_str(), pane)
                .map_err(LeaderError::Validation)?;
            let team = &mut state["teams"][team_id.as_str()];
            if crate::direct_delivery::pi_pane::stamp_caller(&mut team["leader_receiver"])
                .map_err(LeaderError::Validation)?
            {
                for key in ["team_owner", "leader_client"] {
                    let receiver = &team["leader_receiver"];
                    if team[key]["pane_id"] == receiver["pane_id"]
                        && team[key]["leader_session_uuid"] == receiver["leader_session_uuid"]
                    {
                        team[key]["pi_occupant"] = receiver["pi_occupant"].clone();
                    }
                }
            }
        }
        write_claim_state(workspace, state, scoped_team, team, expected)
    };
    let bound_pane_id = bound_pane(state);
    if caller_pane.as_str().is_empty() {
        emit_lease_refusal(
            event_log,
            LeaseReason::NotInTmuxPane,
            state,
            bound_pane_id.as_deref(),
            None,
            team_id,
        )?;
        return Ok(refused(
            LeaseReason::NotInTmuxPane,
            "run team-agent claim-leader from the leader's tmux pane",
            None,
            None,
        ));
    }
    if liveness.liveness(caller_pane.as_str()) != PaneLiveness::Live {
        emit_lease_refusal(
            event_log,
            LeaseReason::CallerPaneNotLive,
            state,
            bound_pane_id.as_deref(),
            Some(caller_pane.as_str()),
            team_id,
        )?;
        return Ok(refused(
            LeaseReason::CallerPaneNotLive,
            "run team-agent claim-leader from a live tmux pane",
            None,
            None,
        ));
    }
    let non_empty_caller_pane = NonEmptyPaneId::try_from_pane(caller_pane)?;
    let bound_endpoint_matches_caller = caller_target.as_deref()
        .and_then(|target| target.endpoint.as_deref())
        .map(|endpoint| get_path_str(state, &["leader_receiver", "tmux_socket"])
            .is_some_and(|bound| tmux_endpoints_match(&bound, endpoint)))
        .unwrap_or_else(|| bound_endpoint_matches_current_process(state))
        && caller_pane_info.is_none_or(|pane| same_receiver_instance(&expected_receiver, pane));
    let caller_is_worker = caller_target.as_deref().and_then(|target| target.endpoint.as_deref())
        .zip(caller_pane_info).is_some_and(|(endpoint, observed)|
            crate::topology::active_worker_on_endpoint(state, endpoint, observed).is_some());
    if caller_is_worker {
        emit_lease_refusal(event_log, LeaseReason::CallerNotLeaderShaped, state,
            bound_pane_id.as_deref(), Some(caller_pane.as_str()), team_id)?;
        return Ok(refused(LeaseReason::CallerNotLeaderShaped,
            "the caller's socket/pane is an active worker; run from the actual leader pane",
            None, bound_pane_id.clone().map(PaneId::new)));
    }
    // A clean stop releases the receiver, not ownership. Restore the selected
    // team's lease (same UUID and epoch) only for the same live pane instance.
    let restored = caller_target.as_deref().zip(caller_pane_info)
        .and_then(|(target, observed)| {
            let uuid = retained_owner_session(state, target.endpoint.as_deref()?, observed)?;
            Some(make_receiver(target.provider, &non_empty_caller_pane,
                &crate::model::ids::LeaderSessionUuid::new(uuid.to_owned()), pre_epoch,
                Discovery::ClaimLeader, Some(observed.clone())))
        });
    let self_renewal = restored.is_some();
    #[cfg(unix)]
    let retained_rpc = if self_renewal
        && crate::structured::managed(&expected_owner)
        && expected_owner.get("nested_worker").is_none()
    {
        Some(super::start::rpc::retained_metadata(&expected_owner))
    } else {
        None
    };
    if let Some(receiver) = restored {
        write_receiver_to_state(state, &receiver)?;
    }
    if bound_pane_id.as_deref() == Some(caller_pane.as_str()) && (self_renewal || (expected_receiver.is_object() && bound_endpoint_matches_caller)) {
        #[cfg(unix)]
        if crate::structured::managed(&expected_receiver) || crate::structured::managed(&expected_owner)
        {
            if launch_metadata.is_some() || caller_pane_info.is_none() {
                return Err(LeaderError::Validation(
                    "cannot replace a managed Pi RPC host in place".into(),
                ));
            }
            if !self_renewal {
                super::start::rpc::verify_caller(workspace, team_id.as_str(), &expected_receiver)
                    .map_err(LeaderError::Validation)?;
            }
            if let Some(target) = caller_target.as_deref_mut() {
                // The pane hosts a relay; keep the receiver or retained owner's provider.
                target.provider = prior_provider(state);
                target.attribution = ProviderAttribution::Attributed;
                // Keep the canonical socket spelling pinned by the live relay.
                target.endpoint = expected_owner["tmux_socket"].as_str().map(str::to_owned);
            }
        }
        if let Some(target) = caller_target.as_deref_mut() {
            write_claim_target_pane_nonce(target)?;
        }
        let current_endpoint = crate::tmux_backend::socket_name_from_tmux_env();
        let observed_endpoint = caller_target
            .as_deref()
            .and_then(|target| target.endpoint.as_deref());
        let convergence_candidate = observed_endpoint.or(current_endpoint.as_deref());
        let candidate_source = if observed_endpoint.is_some() {
            Some("observed_target_endpoint")
        } else if current_endpoint.is_some() {
            Some("fallback_tmux_env")
        } else {
            None
        };
        // Launching a leader does not repair/rehome worker topology.
        let (mut topology_convergence, converged) = if launch_metadata.is_some() {
            (None, false)
        } else {
            apply_endpoint_convergence(workspace, state, team_id, convergence_candidate, candidate_source, pre_epoch)
        };
        let observation_refreshed = caller_pane_info.is_some_and(|pane_info| {
            refresh_already_bound_receiver_observation(
                state,
                pane_info,
                observed_endpoint.or(current_endpoint.as_deref()),
                scoped_team.or(team),
                caller_target.as_deref(),
            )
        });
        if let Some(target) = caller_target.as_deref() {
            if let Some(mut owner) = state.get("team_owner").cloned().filter(Value::is_object) {
                owner["pane_id"] = json!(caller_pane.as_str());
                owner["provider"] = json!(target.provider);
                owner["provider_attribution"] = json!(target.attribution);
                owner["tmux_socket"] = json!(observed_endpoint);
                state["team_owner"] = owner.clone();
                crate::state::ownership::write_owner(state, team_id.as_str(),
                    crate::state::ownership::OwnershipWrite::new().with_team_owner(owner));
            }
        }
        #[cfg(unix)]
        if let Some(metadata) = &retained_rpc {
            apply_launch_metadata(state, team_id.as_str(), Some(metadata));
            super::start::rpc::verify_retained(workspace, team_id.as_str(), state, &expected_owner)
                .map_err(LeaderError::Validation)?;
        }
        let publication = publish(state)?;
        #[cfg(unix)]
        if retained_rpc.is_some() {
            super::start::rpc::verify_renewal(
                workspace,
                team_id.as_str(),
                &state["teams"][team_id.as_str()],
                &expected_owner,
            )
            .map_err(LeaderError::Validation)?;
        }
        if let Some(receipt) = registry_receipt.as_deref_mut() { *receipt = publication; }
        if converged || observation_refreshed {
            if observation_refreshed {
                event_log.write(
                    "leader_receiver.observation_refreshed",
                    json!({
                        "pane_id": caller_pane.as_str(),
                        "owner_epoch": pre_epoch.0,
                        "owner_changed": false,
                        "source": "claim_leader_already_bound",
                    }),
                )?;
            }
            if converged {
                topology_convergence = verify_persisted_topology_convergence(
                    workspace,
                    team_id.as_str(),
                    topology_convergence,
                    pre_epoch,
                )?;
                if topology_convergence
                    .as_ref()
                    .and_then(|metadata| metadata.get("status"))
                    .and_then(Value::as_str)
                    != Some("converged")
                {
                    return Ok(convergence_persistence_refusal(
                        topology_convergence,
                        pre_epoch,
                        Some(caller_pane.clone()),
                    ));
                }
            }
        }
        return Ok(LeaseResult {
            ok: true,
            resolved_team: None,
            // This branch republishes the observed binding and registry; it is not a no-op.
            status: LeaseStatus::Claimed,
            receiver: state_receiver(state),
            owner: state_owner(state),
            owner_epoch: Some(pre_epoch),
            reason: None,
            action: None,
            bound_pane_id: Some(caller_pane.clone()),
            topology_convergence,
            attach_window_failures: None,
        });
    }
    // Reusing the stopped owner's address is not proof of succession. If the
    // physical renewal above failed, even a proven-dead predecessor requires
    // an explicit takeover at this same address.
    let same_retained_address = caller_target.as_deref().and_then(|target| target.endpoint.as_deref())
        .zip(caller_pane_info).is_some_and(|(endpoint, pane)| retained_owner_at(state, endpoint, pane));
    let owner_live = if crate::state::node_owner::is_node(&state["team_owner"])
        || state["team_owner"].get("host").is_some()
        || state["team_owner"]["transport_kind"] == "codex_app_server"
    {
        observed_bound_leader_live(state)?.unwrap_or(true)
    } else if same_retained_address {
        true
    } else if caller_target.as_deref().and_then(|target| target.endpoint.as_ref()).is_some() {
        // Unknown ownership is not proof of death; automatic inception is non-forcing.
        observed_bound_leader_live(state)?.unwrap_or(true)
    } else {
        bound_pane_id.as_deref().is_some_and(|pane| {
            if pane == caller_pane.as_str() && !bound_endpoint_matches_caller { return false; }
            liveness.liveness(pane) != PaneLiveness::Dead
        })
    };
    if owner_live && !confirm {
        emit_lease_refusal(
            event_log,
            LeaseReason::PreviousOwnerAliveRefused,
            state,
            bound_pane_id.as_deref(),
            Some(caller_pane.as_str()),
            team_id,
        )?;
        return Ok(refused(
            LeaseReason::ForceConfirmRequired,
            "rerun with --confirm to take over the live leader pane",
            Some(pre_epoch),
            bound_pane_id.clone().map(PaneId::new),
        ));
    }
    if let Some(locked) = locked_runtime_state(workspace, scoped_team)? {
        let locked_epoch = current_owner_epoch(&locked);
        if locked_epoch != pre_epoch {
            emit_lease_refusal(
                event_log,
                LeaseReason::OwnerEpochAdvanced,
                state,
                bound_pane_id.as_deref(),
                Some(caller_pane.as_str()),
                team_id,
            )?;
            return Ok(refused(
                LeaseReason::OwnerEpochAdvanced,
                "",
                Some(OwnerEpoch(locked_epoch.0.max(pre_epoch.0))),
                bound_pane_id.clone().map(PaneId::new),
            ));
        }
        let locked_bound_pane = bound_pane(&locked);
        let locked_owner_live = if crate::state::node_owner::is_node(&locked["team_owner"])
            || locked["team_owner"].get("host").is_some()
            || locked["team_owner"]["transport_kind"] == "codex_app_server"
            || caller_target.as_deref().and_then(|target| target.endpoint.as_ref()).is_some()
        {
            observed_bound_leader_live(&locked)?.unwrap_or(true)
        } else {
            locked_bound_pane.as_deref().is_some_and(|pane| {
                pane != caller_pane.as_str() && liveness.liveness(pane) == PaneLiveness::Live
            })
        };
        if locked_owner_live && !confirm {
            emit_lease_refusal(
                event_log,
                LeaseReason::OwnerEpochAdvanced,
                &locked,
                locked_bound_pane.as_deref(),
                Some(caller_pane.as_str()),
                team_id,
            )?;
            return Ok(refused(
                LeaseReason::OwnerEpochAdvanced,
                "",
                Some(locked_epoch),
                locked_bound_pane.clone().map(PaneId::new),
            ));
        }
    }
    // E51 (0.3.26 P0, lease guard): refuse to write the leader binding when the
    // caller pane is a REGISTERED WORKER pane. Without this, claim_leader from a
    // worker's tmux pane overwrites leader_receiver.pane_id with the worker's
    // pane → delivery routes worker messages to itself (loop) and the leader
    // loses its handle (the macmini "hand-handle mapping 灾难" truth source).
    if let Some(pane) = caller_pane_info {
        use crate::topology::WorkerPaneBindingMatch;
        let endpoint = caller_target
            .as_deref()
            .and_then(|target| target.endpoint.as_deref());
        let worker = if endpoint
            .zip(crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(state)))
            .is_none_or(|(observed, (recorded, _))| tmux_endpoints_match(observed, &recorded))
        {
            crate::topology::classify_registered_worker_for_observed_pane(state, pane)
        } else {
            WorkerPaneBindingMatch::NoMatch
        };
        // A relay can move independently of the child's worker endpoint.
        // Fence it even if the legacy pane tuple no longer matches.
        #[cfg(unix)]
        let worker = if let Some((parent, agent)) = endpoint
            .filter(|_| launch_metadata.is_none())
            .and_then(|socket| crate::structured::nested::worker_on_endpoint(state, socket, pane))
        {
            let session = scoped_team.filter(|_| confirm).and_then(|team| {
                crate::structured::nested::reclaim_session(workspace, state, team, parent, &agent)
            });
            if let Some((target, uuid)) = caller_target.as_deref_mut().zip(session) {
                target.leader_session_uuid = Some(uuid);
                target.provider = prior_provider(state);
                target.attribution = ProviderAttribution::Attributed;
                WorkerPaneBindingMatch::NoMatch
            } else {
                WorkerPaneBindingMatch::LiveSameWorker { agent_id: agent }
            }
        } else {
            worker
        };
        match worker {
            WorkerPaneBindingMatch::LiveSameWorker { agent_id } => {
                emit_lease_refusal(
                    event_log,
                    LeaseReason::CallerNotLeaderShaped,
                    state,
                    bound_pane_id.as_deref(),
                    Some(caller_pane.as_str()),
                    team_id,
                )?;
                return Ok(refused(
                    LeaseReason::CallerNotLeaderShaped,
                    &format!(
                        "pane {} is registered as worker {agent_id}; \
                         run claim-leader from the leader's own pane, not a worker pane",
                        caller_pane.as_str()
                    ),
                    None,
                    bound_pane_id.clone().map(PaneId::new),
                ));
            }
            WorkerPaneBindingMatch::Stale { agent_id, reason } => {
                event_log.write(
                    "leader_receiver.worker_pane_binding_ignored",
                    json!({
                        "agent_id": agent_id,
                        "pane_id": caller_pane.as_str(),
                        "reason": reason,
                    }),
                )?;
            }
            WorkerPaneBindingMatch::IncompleteLegacy { agent_id } => {
                event_log.write(
                    "leader_receiver.worker_pane_binding_ignored",
                    json!({
                        "agent_id": agent_id,
                        "pane_id": caller_pane.as_str(),
                        "reason": "incomplete_legacy_tuple",
                    }),
                )?;
            }
            WorkerPaneBindingMatch::NoMatch => {}
        }
    }
    let reason = if bound_pane_id.is_some() && owner_live && confirm {
        LeaseReason::ConfirmedTakeover
    } else if bound_pane_id.is_some() {
        LeaseReason::PreviousOwnerPaneDead
    } else {
        LeaseReason::VacantAcquired
    };
    if let Some(target) = caller_target.as_deref_mut() {
        write_claim_target_pane_nonce(target)?;
    }
    let mut identity = leader_identity_context(workspace, Some(team_id.as_str()), Some(state))?;
    if let Some(uuid) = caller_target
        .as_deref()
        .and_then(|target| target.leader_session_uuid.as_ref()) {
        identity.leader_session_uuid = uuid.clone();
    } else if let Some((target, pane)) = caller_target.as_deref().zip(caller_pane_info) {
        // Renewals already returned above. A new explicit claim belongs to
        // the observed pane lifetime, never to the predecessor in team state.
        let instance = json!([
            identity.machine_fingerprint,
            target.endpoint,
            pane.pane_id,
            pane.pane_pid,
            pane.pane_pid.and_then(crate::lifecycle::carrier::birth_identity),
            target.binding_nonce,
        ]);
        identity.leader_session_uuid = crate::model::ids::LeaderSessionUuid::derive(
            &instance.to_string(),
            &identity.workspace_abspath.to_string_lossy(),
            &identity.os_user,
            team_id.as_str(),
        )?;
    }
    let next_epoch = OwnerEpoch(pre_epoch.0.saturating_add(1));
    let provider = caller_target
        .as_deref()
        .map_or_else(|| prior_provider(state), |target| target.provider);
    let observed_endpoint = caller_target
        .as_deref()
        .and_then(|target| target.endpoint.clone());
    let mut receiver = make_receiver(
        provider,
        &non_empty_caller_pane,
        &identity.leader_session_uuid,
        next_epoch,
        Discovery::ClaimLeader,
        caller_target
            .as_deref()
            .and_then(|target| target.pane_info.clone()),
    );
    if let Some(target) = caller_target.as_deref() {
        receiver.provider_attribution = Some(target.attribution);
        receiver.scope_authority.clone_from(&target.scope_authority);
        receiver
            .authorized_team_workspace
            .clone_from(&target.authorized_team_workspace);
        receiver.binding_nonce.clone_from(&target.binding_nonce);
    }
    if let Some(endpoint) = observed_endpoint.as_ref() {
        receiver.tmux_socket = Some(endpoint.clone());
    }
    let mut owner = make_owner(provider, &non_empty_caller_pane, &identity, next_epoch);
    owner.provider_attribution = receiver.provider_attribution;
    write_binding_to_state(state, &receiver, &owner)?;
    let candidate_source = if observed_endpoint.is_some() {
        Some("observed_target_endpoint")
    } else if receiver.tmux_socket.is_some() {
        Some("fallback_tmux_env")
    } else {
        None
    };
    let (mut topology_convergence, converged) = if launch_metadata.is_some() {
        (None, false)
    } else {
        apply_endpoint_convergence(workspace, state, team_id, receiver.tmux_socket.as_deref(), candidate_source, next_epoch)
    };
    if let Some(observed) = caller_pane_info {
        refresh_already_bound_receiver_observation(state, observed,
            observed_endpoint.as_deref(), Some(team_id.as_str()), caller_target.as_deref());
    }
    let publication = publish(state)?;
    if state["teams"][team_id.as_str()]["leader_receiver"]["mode"] == "structured" {
        receiver.mode = ReceiverMode::Structured;
    }
    if let Some(receipt) = registry_receipt { *receipt = publication; }
    if converged {
        topology_convergence = verify_persisted_topology_convergence(
            workspace,
            team_id.as_str(),
            topology_convergence,
            next_epoch,
        )?;
        if topology_convergence
            .as_ref()
            .and_then(|metadata| metadata.get("status"))
            .and_then(Value::as_str)
            != Some("converged")
        {
            return Ok(convergence_persistence_refusal(
                topology_convergence,
                next_epoch,
                Some(caller_pane.clone()),
            ));
        }
    }
    let uuid_prefix = identity
        .leader_session_uuid
        .as_str()
        .chars()
        .take(8)
        .collect::<String>();
    if reason == LeaseReason::PreviousOwnerPaneDead {
        event_log.write(
            super::LeaderEvent::OwnerAdoptedOnRestart.name(),
            json!({
                "reason": serde_json::to_value(reason)?,
                "old_pane_id": bound_pane_id,
                "new_pane_id": caller_pane.as_str(),
                "owner_epoch": next_epoch.0,
                "uuid_prefix": uuid_prefix,
                "team_id": team_id.as_str(),
                "host": owner.machine_fingerprint,
                "os_user": identity.os_user,
            }),
        )?;
    }
    event_log.write(
        super::LeaderEvent::ReceiverRebindApplied.name(),
        json!({
            "reason": serde_json::to_value(reason)?,
            "old_pane_id": bound_pane_id,
            "new_pane_id": caller_pane.as_str(),
            "owner_epoch": next_epoch.0,
            "uuid_prefix": uuid_prefix,
            "team_id": team_id.as_str(),
        }),
    )?;
    event_log.write(
        super::LeaderEvent::OwnerEpochAdvanced.name(),
        json!({
            "reason": serde_json::to_value(reason)?,
            "old_pane_id": bound_pane_id,
            "new_pane_id": caller_pane.as_str(),
            "owner_epoch": next_epoch.0,
            "uuid_prefix": uuid_prefix,
            "team_id": team_id.as_str(),
        }),
    )?;
    Ok(LeaseResult {
        ok: true,
        status: LeaseStatus::Claimed,
        resolved_team: None,
        receiver: Some(receiver),
        owner: Some(owner),
        owner_epoch: Some(next_epoch),
        reason: Some(reason),
        action: None,
        bound_pane_id: Some(caller_pane.clone()),
        topology_convergence,
        attach_window_failures: None,
    })
}

fn apply_endpoint_convergence(
    workspace: &Path,
    state: &mut Value,
    team_id: &TeamKey,
    candidate_endpoint: Option<&str>,
    candidate_source: Option<&'static str>,
    owner_epoch: OwnerEpoch,
) -> (Option<Value>, bool) {
    let explicit_candidate = candidate_endpoint
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_string);
    let (candidate_endpoint, candidate_source) = if let Some(endpoint) = explicit_candidate {
        (endpoint, candidate_source.unwrap_or("candidate"))
    } else if let Some(endpoint) = state_tmux_socket_candidate(state, team_id.as_str()) {
        (endpoint, "fallback_state")
    } else {
        return (None, false);
    };
    match crate::topology::endpoint_convergence_decision(
        state,
        team_id.as_str(),
        &candidate_endpoint,
    ) {
        crate::topology::EndpointConvergenceDecision::NoConflict => (None, false),
        crate::topology::EndpointConvergenceDecision::Unknown => (
            Some(json!({
                "status": "unknown",
                "new_tmux_endpoint": candidate_endpoint,
                "candidate_source": candidate_source,
                "owner_epoch": owner_epoch.0,
                "persisted": false,
                "checked_paths": convergence_checked_paths(team_id.as_str()),
            })),
            false,
        ),
        crate::topology::EndpointConvergenceDecision::RefuseLiveOldEndpoint {
            old_endpoint,
            new_endpoint,
            reason,
        } => (
            Some(json!({
                "status": "not_converged_old_endpoint_live",
                "old_tmux_endpoint": old_endpoint,
                "new_tmux_endpoint": new_endpoint,
                "reason": reason,
                "candidate_source": candidate_source,
                "owner_epoch": owner_epoch.0,
                "persisted": false,
                "checked_paths": convergence_checked_paths(team_id.as_str()),
                "action": format!(
                    "old tmux endpoint {old_endpoint} still has this team's session or pane tuple; run team-agent doctor --json before retrying restart"
                ),
            })),
            false,
        ),
        crate::topology::EndpointConvergenceDecision::Converge {
            old_endpoint,
            new_endpoint,
            reason,
        } => {
            let metadata = json!({
                "status": "converged",
                "old_tmux_endpoint": old_endpoint,
                "new_tmux_endpoint": new_endpoint,
                "reason": reason,
                "candidate_source": candidate_source,
                "owner_epoch": owner_epoch.0,
            });
            // Pane numbers are server-local, not identities. Never carry a dead
            // endpoint\'s cached worker target onto an unrelated shared server.
            if crate::state::projection::team_state_key(state) == team_id.as_str() {
                invalidate_worker_endpoint_bindings(state, workspace, team_id.as_str());
            }
            if let Some(team) = state.get_mut("teams").and_then(|teams| teams.get_mut(team_id.as_str())) {
                invalidate_worker_endpoint_bindings(team, workspace, team_id.as_str());
            }
            write_endpoint_fields(state, team_id.as_str(), &new_endpoint);
            write_convergence_marker(state, team_id.as_str(), &metadata);
            (Some(metadata), true)
        }
    }
}

fn invalidate_worker_endpoint_bindings(state: &mut Value, workspace: &Path, team: &str) {
    if state.get("session_name").and_then(Value::as_str) == Some(format!("team-{team}").as_str()) {
        state["session_name"] = json!(crate::compiler::default_session_name(workspace, team));
    }
    if let Some(agents) = state.get_mut("agents").and_then(Value::as_object_mut) {
        for agent in agents.values_mut() {
            // Native seats own independent endpoints; only legacy tmux bindings
            // belong to the workspace endpoint that just changed.
            if !crate::contract_runtime::framework::is_contract(agent) {
                if let Some(agent) = agent.as_object_mut() { agent.remove("pane_id"); }
            }
        }
    }
}

fn state_tmux_socket_candidate(state: &Value, team_id: &str) -> Option<String> {
    state
        .get("tmux_socket")
        .and_then(Value::as_str)
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_string)
        .or_else(|| {
            state
                .get("teams")
                .and_then(Value::as_object)
                .and_then(|teams| teams.get(team_id))
                .and_then(|team| team.get("tmux_socket"))
                .and_then(Value::as_str)
                .filter(|endpoint| !endpoint.is_empty())
                .map(str::to_string)
        })
}

fn write_endpoint_fields(state: &mut Value, team_id: &str, endpoint: &str) {
    if !state.is_object() {
        *state = json!({});
    }
    if let Some(obj) = state.as_object_mut() {
        obj.insert("tmux_endpoint".to_string(), json!(endpoint));
        obj.insert("tmux_socket".to_string(), json!(endpoint));
        obj.insert("tmux_socket_source".to_string(), json!("leader_env"));
        if let Some(team_obj) = obj
            .get_mut("teams")
            .and_then(Value::as_object_mut)
            .and_then(|teams| teams.get_mut(team_id))
            .and_then(Value::as_object_mut)
        {
            team_obj.insert("tmux_endpoint".to_string(), json!(endpoint));
            team_obj.insert("tmux_socket".to_string(), json!(endpoint));
            team_obj.insert("tmux_socket_source".to_string(), json!("leader_env"));
        }
    }
}

/// Persist the user-visible endpoint convergence marker.
///
/// This field is written by real `claim-leader` / `takeover` success paths, so
/// any restart-side harness bypass that keys off it must carry a second
/// production-safety gate such as a fake-only predicate or a `TEAM_AGENT_TEST_*`
/// env var.
fn write_convergence_marker(state: &mut Value, team_id: &str, metadata: &Value) {
    let Some(obj) = state.as_object_mut() else {
        return;
    };
    obj.insert("topology_convergence".to_string(), metadata.clone());
    if let Some(team_obj) = obj
        .get_mut("teams")
        .and_then(Value::as_object_mut)
        .and_then(|teams| teams.get_mut(team_id))
        .and_then(Value::as_object_mut)
    {
        team_obj.insert("topology_convergence".to_string(), metadata.clone());
    }
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn verify_persisted_topology_convergence(
    workspace: &Path,
    team_id: &str,
    metadata: Option<Value>,
    owner_epoch: OwnerEpoch,
) -> Result<Option<Value>, LeaderError> {
    let Some(mut metadata) = metadata else {
        return Ok(None);
    };
    if metadata.get("status").and_then(Value::as_str) != Some("converged") {
        return Ok(Some(metadata));
    }
    let Some(new_endpoint) = metadata
        .get("new_tmux_endpoint")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        mark_convergence_persistence_conflict(&mut metadata, team_id);
        return Ok(Some(metadata));
    };
    let state = crate::state::persist::load_runtime_state(workspace)?;
    if endpoint_convergence_persisted(&state, team_id, &new_endpoint, owner_epoch.0) {
        mark_convergence_persisted(&mut metadata, team_id);
    } else {
        mark_convergence_persistence_conflict(&mut metadata, team_id);
    }
    Ok(Some(metadata))
}

fn endpoint_convergence_persisted(
    state: &Value,
    team_id: &str,
    endpoint: &str,
    owner_epoch: u64,
) -> bool {
    if !endpoint_convergence_node_matches(state, endpoint, owner_epoch) {
        return false;
    }
    state
        .get("teams")
        .and_then(Value::as_object)
        .and_then(|teams| teams.get(team_id))
        .is_some_and(|team| endpoint_convergence_node_matches(team, endpoint, owner_epoch))
}

fn endpoint_convergence_node_matches(node: &Value, endpoint: &str, owner_epoch: u64) -> bool {
    node.get("tmux_endpoint").and_then(Value::as_str) == Some(endpoint)
        && node.get("tmux_socket").and_then(Value::as_str) == Some(endpoint)
        && node.get("tmux_socket_source").and_then(Value::as_str) == Some("leader_env")
        && node
            .get("topology_convergence")
            .and_then(|marker| marker.get("status"))
            .and_then(Value::as_str)
            == Some("converged")
        && node
            .get("topology_convergence")
            .and_then(|marker| marker.get("owner_epoch"))
            .and_then(Value::as_u64)
            == Some(owner_epoch)
}

fn mark_convergence_persisted(metadata: &mut Value, team_id: &str) {
    let Some(obj) = metadata.as_object_mut() else {
        return;
    };
    obj.insert("persisted".to_string(), json!(true));
    obj.insert(
        "checked_paths".to_string(),
        json!(convergence_checked_paths(team_id)),
    );
}

fn mark_convergence_persistence_conflict(metadata: &mut Value, team_id: &str) {
    let Some(obj) = metadata.as_object_mut() else {
        return;
    };
    obj.insert("status".to_string(), json!("persistence_conflict"));
    obj.insert("persisted".to_string(), json!(false));
    obj.insert(
        "checked_paths".to_string(),
        json!(convergence_checked_paths(team_id)),
    );
    obj.insert(
        "action".to_string(),
        json!("endpoint convergence was not durably persisted; retry claim-leader or takeover"),
    );
}

fn convergence_checked_paths(team_id: &str) -> Vec<String> {
    [
        "/tmux_endpoint".to_string(),
        "/tmux_socket".to_string(),
        "/tmux_socket_source".to_string(),
        "/topology_convergence".to_string(),
        format!("/teams/{team_id}/tmux_endpoint"),
        format!("/teams/{team_id}/tmux_socket"),
        format!("/teams/{team_id}/tmux_socket_source"),
        format!("/teams/{team_id}/topology_convergence"),
    ]
    .into_iter()
    .collect()
}

fn convergence_persistence_refusal(
    topology_convergence: Option<Value>,
    owner_epoch: OwnerEpoch,
    bound_pane_id: Option<PaneId>,
) -> LeaseResult {
    LeaseResult {
        ok: false,
        status: LeaseStatus::Refused,
        receiver: None,
        owner: None,
        resolved_team: None,
        owner_epoch: Some(owner_epoch),
        reason: Some(LeaseReason::OwnerEpochAdvanced),
        action: Some(
            "endpoint convergence was not durably persisted; retry claim-leader or takeover"
                .to_string(),
        ),
        bound_pane_id,
        topology_convergence,
        attach_window_failures: None,
    }
}

fn refused(
    reason: LeaseReason,
    action: &str,
    epoch: Option<OwnerEpoch>,
    bound_pane_id: Option<PaneId>,
) -> LeaseResult {
    LeaseResult {
        ok: false,
        status: LeaseStatus::Refused,
        receiver: None,
        owner: None,
        resolved_team: None,
        owner_epoch: epoch,
        reason: Some(reason),
        action: if action.is_empty() {
            None
        } else {
            Some(action.to_string())
        },
        bound_pane_id,
        topology_convergence: None,
        attach_window_failures: None,
    }
}

fn current_owner_epoch(state: &Value) -> OwnerEpoch {
    let owner_epoch = get_path_u64(state, &["team_owner", "owner_epoch"]).filter(|v| *v != 0);
    let receiver_epoch =
        get_path_u64(state, &["leader_receiver", "owner_epoch"]).filter(|v| *v != 0);
    OwnerEpoch(owner_epoch.or(receiver_epoch).unwrap_or(0))
}

fn bound_pane(state: &Value) -> Option<String> {
    get_path_str(state, &["leader_receiver", "pane_id"])
        .filter(|v| !v.is_empty())
        .or_else(|| get_path_str(state, &["team_owner", "pane_id"]).filter(|v| !v.is_empty()))
}


fn same_receiver_instance(record: &Value, observed: &PaneInfo) -> bool {
    crate::topology::leader_pane_identity_error(record, observed).is_none()
        && observed.pane_pid.is_some_and(|pid| {
            crate::lifecycle::carrier::pane_pid(record) == Some(pid)
                && crate::lifecycle::carrier::observe(record, pid).state
                    == crate::lifecycle::carrier::CarrierState::Possible
        })
}

/// An owner retained after shutdown can renew its own receiver. Never use a
/// sibling's binding or the worker server's socket to identify the owner.
fn retained_owner_at(state: &Value, endpoint: &str, observed: &PaneInfo) -> bool {
    let owner = &state["team_owner"];
    state["leader_receiver"].is_null()
        && owner["pane_id"].as_str() == Some(observed.pane_id.as_str())
        && owner["tmux_socket"].as_str().is_some_and(|socket| tmux_endpoints_match(socket, endpoint))
}

fn retained_owner_session<'a>(state: &'a Value, endpoint: &str, observed: &PaneInfo) -> Option<&'a str> {
    if !retained_owner_at(state, endpoint, observed) { return None; }
    let owner = &state["team_owner"];
    if let Some(nonce) = owner["binding_nonce"].as_str().filter(|nonce| !nonce.is_empty()) {
        if observed.leader_env.get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
            .map(String::as_str) != Some(nonce) { return None; }
    }
    // A tmux pane option survives respawn-pane. Verify the carrier as well.
    let pid = observed.pane_pid?;
    if crate::lifecycle::carrier::pane_pid(owner).is_some_and(|recorded| recorded != pid) {
        return None;
    }
    if let Some(birth) = owner["pane_birth_identity"].as_str() {
        if crate::lifecycle::carrier::birth_identity(pid)?.as_str() != birth { return None; }
    } else {
        // Legacy owners retain only the time at which their carrier was claimed.
        let claimed = chrono::DateTime::parse_from_rfc3339(owner["claimed_at"].as_str()?).ok()?;
        if crate::lifecycle::carrier::process_started_at(pid)? > claimed {
            return None;
        }
    }
    owner["leader_session_uuid"].as_str().filter(|uuid| !uuid.is_empty())
}

fn bound_endpoint_matches_current_process(state: &Value) -> bool {
    let Some(bound) =
        get_path_str(state, &["leader_receiver", "tmux_socket"]).filter(|v| !v.is_empty())
    else {
        return true;
    };
    let Some(current) = crate::tmux_backend::socket_name_from_tmux_env() else {
        return false;
    };
    tmux_endpoints_match(&bound, &current)
}

fn tmux_endpoints_match(bound: &str, current: &str) -> bool {
    crate::topology::same_endpoint(bound, current)
}

/// Observe the recorded owner's socket, never a same-numbered caller pane on
/// another server. A proven worker is not a live old leader; a nonce is optional.
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(super) fn observed_bound_leader_live(state: &Value) -> Result<Option<bool>, LeaderError> {
    observed_bound_leader_live_with_budget(state, std::time::Duration::from_millis(500))
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn observed_bound_leader_live_with_budget(
    state: &Value,
    budget: std::time::Duration,
) -> Result<Option<bool>, LeaderError> {
    if crate::state::node_owner::is_node(&state["team_owner"]) { return Ok(Some(true)); }
    #[cfg(unix)]
    if state["team_owner"].get("host").is_some() {
        return Ok(super::start::rpc::process::alive(&state["team_owner"]));
    }
    if state["team_owner"]["transport_kind"] == "codex_app_server"
        || crate::codex_app_server::receiver_is_app_server(&state["leader_receiver"])
    {
        let app = &state["leader_receiver"]["app_server"];
        return Ok(app["socket"]
            .as_str()
            .zip(app["thread_id"].as_str())
            .map(|(s, t)| crate::codex_app_server::recorded_thread_may_be_live(s, t)));
    }
    let Some(pane) = bound_pane(state) else {
        return Ok(
            if state["team_owner"].is_object()
                && state["team_owner"]["status"] != "exited"
                && state["leader_receiver"]["status"] != "exited"
            {
                None
            } else {
                Some(false)
            },
        );
    };
    let anchor = state.get("leader_receiver").filter(|receiver| receiver.is_object())
        .unwrap_or(&state["team_owner"]);
    let Some((endpoint, _)) = crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(anchor))
        .or_else(|| crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(state))) else {
        return Ok(None);
    };
    let targets = match crate::transport_factory::bounded_endpoint_transport(
        &endpoint, std::time::Instant::now() + budget,
    ).list_targets() {
        Ok(targets) => targets,
        Err(crate::transport::TransportError::Subprocess { code: Some(1), stderr, .. })
            if stderr.starts_with("no server running on ")
                || (stderr.starts_with("error connecting to ")
                    && (stderr.contains("No such file or directory") || stderr.contains("Connection refused"))) => {
            return Ok(Some(false));
        }
        Err(error) => {
            let text = error.to_string();
            if let Some(stderr) = text.split("native probe exit Some(1): ").nth(1) {
                if stderr.starts_with("no server running on ")
                    || (stderr.starts_with("error connecting to ")
                        && (stderr.contains("No such file or directory") || stderr.contains("Connection refused"))) {
                    return Ok(Some(false));
                }
            }
            return Err(LeaderError::Tmux(text));
        }
    };
    let Some(target) = targets.iter().find(|target| target.pane_id.as_str() == pane) else {
        return Ok(Some(false));
    };
    if crate::topology::active_worker_on_endpoint(state, &endpoint, target).is_some() {
        return Ok(Some(false));
    }
    if target.pane_pid.is_none() && anchor.get("pane_pid").is_some_and(|pid| !pid.is_null()) {
        return Ok(None); // An incomplete observation is not proof of death.
    }
    if crate::topology::leader_pane_identity_error(anchor, target).is_some() {
        return Ok(Some(false));
    }
    Ok(Some(true))
}

#[cfg(test)]
mod bound_lifetime_tests {
    use super::*;

    #[test]
    #[serial_test::serial(env)]
    fn bound_leader_liveness_uses_recorded_instance_and_preserves_unknown() -> crate::TestResult {
        let endpoint = "/tmp/leader-lifetime-unit.sock";
        let mut state = json!({"tmux_socket":endpoint, "agents":{},
            "leader_receiver":{"pane_id":"%0", "tmux_socket":endpoint, "pane_pid":123, "binding_nonce":"bound"}});
        let mut pane = PaneInfo {
            pane_id: PaneId::new("%0"), session: crate::transport::SessionName::new("leader"),
            window_index: None, window_name: None, pane_index: None, tty: None,
            current_command: None, current_path: None, active: false,
            pane_pid: Some(123), leader_env: Default::default(),
        };
        for (pid, nonce, expected) in [
            (Some(123), None, Some(true)),
            (Some(123), Some("bound"), Some(true)),
            (Some(999), None, Some(false)),
            (Some(123), Some("foreign"), Some(false)),
            (None, None, None),
        ] {
            pane.pane_pid = pid;
            pane.leader_env.clear();
            if let Some(nonce) = nonce {
                pane.leader_env.insert(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY.into(), nonce.into());
            }
            let transport = crate::transport::test_support::OfflineTransport::default()
                .with_tmux_endpoint(endpoint).with_targets(vec![pane.clone()]);
            let live = crate::transport_factory::with_leader_endpoint_transport(endpoint, transport, || {
                observed_bound_leader_live(&state).map_err(Box::new)
            })?;
            assert_eq!(live, expected);
        }
        state["leader_receiver"] = json!({"pane_id":"%0", "tmux_socket":endpoint});
        let transport = crate::transport::test_support::OfflineTransport::default()
            .with_tmux_endpoint(endpoint).with_targets(vec![pane]);
        let live = crate::transport_factory::with_leader_endpoint_transport(endpoint, transport, || {
            observed_bound_leader_live(&state).map_err(Box::new)
        })?;
        assert_eq!(live, Some(true));
        let transport = crate::transport::test_support::OfflineTransport::default()
            .with_tmux_endpoint(endpoint).with_list_targets_error("unknown probe failure");
        crate::transport_factory::with_leader_endpoint_transport(endpoint, transport, || {
            assert!(observed_bound_leader_live(&state).is_err());
        });
        Ok(())
    }
}

fn prior_provider(state: &Value) -> Provider {
    get_path_str(state, &["leader_receiver", "provider"])
        .or_else(|| get_path_str(state, &["team_owner", "provider"]))
        .map_or(super::GENERIC_LEADER_PROVIDER, |raw| {
            parse_provider(&raw).unwrap_or(Provider::Agy)
        })
}

struct LeaderClaimTarget {
    provider: Provider,
    attribution: ProviderAttribution,
    leader_session_uuid: Option<crate::model::ids::LeaderSessionUuid>,
    pane_info: Option<PaneInfo>,
    endpoint: Option<String>,
    scope_authority: Option<String>,
    authorized_team_workspace: Option<PathBuf>,
    binding_nonce: Option<String>,
}

#[derive(Clone)]
struct ClaimLeaderTargetCandidate {
    info: PaneInfo,
    endpoint: Option<String>,
}

fn select_claim_authority<'a>(
    workspace: &Path,
    state: &Value,
    targets: &'a [ClaimLeaderTargetCandidate],
    caller: &str,
) -> Option<&'a ClaimLeaderTargetCandidate> {
    let caller_endpoint = crate::tmux_backend::socket_name_from_tmux_env();
    targets
        .iter()
        .filter(|target| {
            target.info.pane_id.as_str() == caller
                && crate::state::caller::owns_process(&target.info)
                && caller_endpoint.as_deref().is_none_or(|endpoint| target.endpoint.as_deref()
                    .is_some_and(|observed| tmux_endpoints_match(endpoint, observed)))
        })
        .min_by_key(|target| {
            let recorded = target
                .endpoint
                .as_deref()
                .is_some_and(|endpoint| state_records_pane_endpoint(state, caller, endpoint));
            let in_workspace = target.info.current_path.as_deref().is_some_and(|path| {
                crate::messaging::leader_channel::path_is_in_workspace(path, workspace)
            });

            (
                !recorded,
                !in_workspace,

                target.info.pane_pid.unwrap_or(u32::MAX),
                target.info.session.as_str().to_string(),
                target.info.window_index.unwrap_or(u32::MAX),
                target.info.pane_index.unwrap_or(u32::MAX),
                target.info.tty.clone().unwrap_or_default(),
            )
        })
}

fn authoritative_observed_endpoint(
    workspace: &Path,
    state: &Value,
    targets: &[ClaimLeaderTargetCandidate],
    authority: &ClaimLeaderTargetCandidate,
) -> Option<String> {
    if crate::tmux_backend::socket_name_from_tmux_env().is_some() {
        return authority.endpoint.clone();
    }
    let recorded = state_recorded_tmux_endpoints(state);
    let workspace_name = crate::tmux_backend::socket_name_for_workspace(workspace);
    let workspace_path = crate::tmux_backend::socket_path_for_workspace(workspace);
    targets
        .iter()
        .filter(|candidate| candidate.info == authority.info)
        .filter_map(|candidate| candidate.endpoint.as_ref())
        .min_by_key(|endpoint| {
            let canonical_workspace_endpoint = endpoint.as_str() == workspace_name
                || workspace_path
                    .as_ref()
                    .is_some_and(|path| path.to_string_lossy().as_ref() == endpoint.as_str());
            (
                !state_records_pane_endpoint(state, authority.info.pane_id.as_str(), endpoint),
                !recorded.contains(endpoint.as_str()),
                !canonical_workspace_endpoint,
                !Path::new(endpoint.as_str()).is_absolute(),
                endpoint.as_str(),
            )
        })
        .cloned()
}

fn claim_leader_targets(workspace: &Path, state: &Value) -> Vec<ClaimLeaderTargetCandidate> {
    let mut targets = Vec::new();
    if let Some(endpoint) = crate::tmux_backend::socket_name_from_tmux_env() {
        let backend = crate::transport_factory::leader_endpoint_transport(&endpoint);
        let resolved_endpoint = backend.tmux_endpoint();
        targets.extend(
            backend
                .list_targets()
                .unwrap_or_default()
                .into_iter()
                .map(|info| ClaimLeaderTargetCandidate {
                    info,
                    endpoint: resolved_endpoint.clone(),
                }),
        );
    }
    for endpoint in state_recorded_tmux_endpoints(state) {
        let backend = crate::transport_factory::leader_endpoint_transport(&endpoint);
        let resolved_endpoint = backend.tmux_endpoint();
        targets.extend(
            backend
                .list_targets()
                .unwrap_or_default()
                .into_iter()
                .map(|info| ClaimLeaderTargetCandidate {
                    info,
                    endpoint: resolved_endpoint.clone(),
                }),
        );
    }
    let workspace_backend = crate::transport_factory::tmux_workspace_transport(workspace);
    let workspace_endpoint = workspace_backend.tmux_endpoint();
    targets.extend(
        workspace_backend
            .list_targets()
            .unwrap_or_default()
            .into_iter()
            .map(|info| ClaimLeaderTargetCandidate {
                info,
                endpoint: workspace_endpoint.clone(),
            }),
    );
    let default_backend = crate::transport_factory::tmux_default_transport();
    let default_endpoint = default_backend.tmux_endpoint();
    targets.extend(
        default_backend
            .list_targets()
            .unwrap_or_default()
            .into_iter()
            .map(|info| ClaimLeaderTargetCandidate {
                info,
                endpoint: default_endpoint.clone(),
            }),
    );
    targets
}

fn claim_target_with_provider(target: &PaneInfo, provider: Provider) -> LeaderClaimTarget {
    LeaderClaimTarget {
        provider,
        attribution: ProviderAttribution::Attributed,
        leader_session_uuid: None,
        pane_info: Some(target.clone()),
        endpoint: None,
        scope_authority: None,
        authorized_team_workspace: None,
        binding_nonce: None,
    }
}


#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn write_claim_target_pane_nonce(target: &mut LeaderClaimTarget) -> Result<(), LeaderError> {
    if target.scope_authority.is_none() {
        return Ok(());
    }
    let endpoint = target.endpoint.as_deref().ok_or_else(|| {
        LeaderError::Validation("explicit claim is missing its tmux endpoint".to_string())
    })?;
    let pane = target
        .pane_info
        .as_ref()
        .map(|info| &info.pane_id)
        .ok_or_else(|| {
            LeaderError::Validation("explicit claim is missing its pane observation".to_string())
        })?;
    let Some(nonce) = target.binding_nonce.as_deref() else { return Ok(()); };
    let live_nonce = target
        .pane_info
        .as_ref()
        .and_then(|info| {
            info.leader_env
                .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                .map(String::as_str)
        })
        .filter(|nonce| !nonce.is_empty());
    // The pane option is the pane-instance identity shared by all authorized
    // teams. Rewriting an observed value would revoke another team's grant.
    let effective_nonce = if let Some(live_nonce) = live_nonce {
        live_nonce.to_string()
    } else {
        match tmux_backend_for_endpoint(endpoint).set_pane_binding_nonce_if_unset(pane, nonce) {
            Ok(nonce) => nonce,
            Err(error) => {
                // Compatibility metadata for older helpers, never a delivery gate.
                eprintln!("team_agent::leader optional nonce refresh unavailable: {error}");
                target.binding_nonce = None;
                return Ok(());
            }
        }
    };
    target.binding_nonce = Some(effective_nonce);
    Ok(())
}

fn canonical_workspace(workspace: &Path) -> PathBuf {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
}

fn next_pane_binding_nonce(workspace: &Path, endpoint: &str, pane: &PaneId) -> String {
    crate::tmux_backend::next_pane_binding_nonce(workspace, endpoint, pane)
}

fn pane_binding_nonce_for_claim(
    workspace: &Path,
    endpoint: &str,
    pane: &PaneId,
    live_nonce: Option<&str>,
) -> String {
    live_nonce
        .filter(|nonce| !nonce.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| next_pane_binding_nonce(workspace, endpoint, pane))
}










/// `AnyPaneLiveness` — minimal "does this tmux pane id exist in the server's current
/// target list?" probe. Unlike [`TargetScanLiveness`], it does NOT additionally require
/// the pane to be running a leader-shaped command (claude/codex/fake) or to match the
/// workspace cwd. Explicit claim/takeover only require a positive caller pane source
/// that is live; ownership replacement stays inside the normal lease write path.
struct AnyPaneLiveness {
    live_panes: std::collections::BTreeSet<String>,
}

impl AnyPaneLiveness {
    fn from_claim_targets(targets: &[ClaimLeaderTargetCandidate]) -> Self {
        Self {
            live_panes: targets
                .iter()
                .map(|target| target.info.pane_id.as_str().to_string())
                .collect(),
        }
    }
}

impl crate::state::owner_gate::PaneLivenessProbe for AnyPaneLiveness {
    fn liveness(&self, pane_id: &str) -> PaneLiveness {
        if self.live_panes.contains(pane_id) {
            PaneLiveness::Live
        } else {
            PaneLiveness::Dead
        }
    }
}




#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn locked_runtime_state(
    workspace: &Path,
    scoped_team: Option<&str>,
) -> Result<Option<Value>, LeaderError> {
    let path = crate::state::persist::runtime_state_path(workspace);
    if !path.try_exists()? {
        return Ok(None);
    }
    let raw = crate::state::persist::load_runtime_state_without_migrations(workspace)?;
    let state = if let Some(team) = scoped_team {
        crate::state::projection::project_top_level_view(&raw, team)
    } else {
        raw
    };
    Ok(Some(state))
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn emit_lease_refusal(
    event_log: &crate::event_log::EventLog,
    reason: LeaseReason,
    state: &Value,
    old_pane: Option<&str>,
    new_pane: Option<&str>,
    team_id: &TeamKey,
) -> Result<(), LeaderError> {
    let event = if reason.is_rebind_required() {
        super::LeaderEvent::ReceiverRebindRequired
    } else {
        super::LeaderEvent::ReceiverClaimRefused
    };
    let uuid_prefix = get_path_str(state, &["team_owner", "leader_session_uuid"])
        .unwrap_or_default()
        .chars()
        .take(8)
        .collect::<String>();
    let host = get_path_str(state, &["team_owner", "machine_fingerprint"])
        .unwrap_or_else(|| "local-machine".to_string());
    let os_user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    event_log.write(
        event.name(),
        json!({
            "reason": serde_json::to_value(reason)?,
            "old_pane_id": old_pane,
            "new_pane_id": new_pane,
            "uuid_prefix": uuid_prefix,
            "team_id": team_id.as_str(),
            "host": host,
            "os_user": os_user,
        }),
    )?;
    Ok(())
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn authorize_fresh_caller_receiver(
    workspace: &Path,
    receiver: &mut LeaderReceiver,
    pane: &NonEmptyPaneId,
    source: LeaseSource,
    require_current: bool,
    caller_target: Option<&PaneInfo>,
    nonce_writer: Option<&NonceWriter<'_>>,
) -> Result<(), LeaderError> {
    if !matches!(source, LeaseSource::QuickStart) || !require_current {
        return Ok(());
    }
    let Some(target) = caller_target else {
        return Ok(());
    };
    if target.pane_id.as_str() != pane.as_pane_id().as_str() {
        return Err(LeaderError::Validation(
            "fresh caller pane observation does not match the bound pane".to_string(),
        ));
    }
    // Quick-start already checked workspace admission. Bind the actual pane
    // lifetime even when tmux cannot report its cwd after a volume remount.
    let Some(endpoint) = receiver
        .tmux_socket
        .as_deref()
        .filter(|endpoint| !endpoint.is_empty())
    else {
        return Err(LeaderError::Validation(
            "fresh cross-workspace caller requires a tmux endpoint".to_string(),
        ));
    };
    if !Path::new(endpoint).is_absolute() {
        return Err(LeaderError::Validation(
            "fresh cross-workspace caller requires an absolute tmux endpoint".to_string(),
        ));
    }
    let pane_id = pane.as_pane_id();
    let live_nonce = if let Some(live_nonce) = target
        .leader_env
        .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
        .filter(|nonce| !nonce.is_empty())
        .cloned()
    {
        live_nonce
    } else {
        let nonce = pane_binding_nonce_for_claim(workspace, endpoint, pane_id, None);
        if let Some(writer) = nonce_writer {
            writer(endpoint, pane_id, &nonce)?
        } else {
            tmux_backend_for_endpoint(endpoint)
                .set_pane_binding_nonce_if_unset(pane_id, &nonce)
                .map_err(|error| LeaderError::Tmux(error.to_string()))?
        }
    };
    receiver.scope_authority = Some(
        crate::messaging::leader_channel::FRESH_CALLER_SCOPE_AUTHORITY.to_string(),
    );
    receiver.authorized_team_workspace = Some(canonical_workspace(workspace));
    receiver.binding_nonce = Some(live_nonce);
    Ok(())
}

fn make_receiver(
    provider: Provider,
    pane: &NonEmptyPaneId,
    uuid: &crate::model::ids::LeaderSessionUuid,
    epoch: OwnerEpoch,
    discovery: Discovery,
    target: Option<PaneInfo>,
) -> LeaderReceiver {
    LeaderReceiver {
        mode: ReceiverMode::DirectTmux,
        status: ReceiverStatus::Attached,
        provider,
        provider_attribution: None,
        pane_id: pane.as_pane_id().clone(),
        session_name: target.as_ref().map(|t| t.session.clone()),
        window_index: target
            .as_ref()
            .and_then(|t| t.window_index.map(|v| v.to_string())),
        window_name: target.as_ref().and_then(|t| t.window_name.clone()),
        pane_index: target
            .as_ref()
            .and_then(|t| t.pane_index.map(|v| v.to_string())),
        pane_tty: target.as_ref().and_then(|t| t.tty.clone()),
        pane_current_command: target.as_ref().and_then(|t| t.current_command.clone()),
        tmux_socket: crate::tmux_backend::socket_name_from_tmux_env(),
        scope_authority: None,
        authorized_team_workspace: None,
        binding_nonce: None,
        fingerprint: target.as_ref().map(receiver_fingerprint),
        leader_session_uuid: Some(uuid.clone()),
        owner_epoch: Some(epoch),
        attached_at: Some(now_ts()),
        discovery: Some(discovery),
        requested_provider: None,
        warning: None,
    }
}

fn receiver_fingerprint(target: &PaneInfo) -> String {
    format!(
        "{}|{}|{}|{}",
        target.session.as_str(),
        target
            .window_index
            .map_or_else(String::new, |v| v.to_string()),
        target
            .pane_index
            .map_or_else(String::new, |v| v.to_string()),
        target.tty.as_deref().unwrap_or("")
    )
}

fn refresh_already_bound_receiver_observation(
    state: &mut Value,
    observed: &PaneInfo,
    observed_endpoint: Option<&str>,
    team_key: Option<&str>,
    claim_target: Option<&LeaderClaimTarget>,
) -> bool {
    let attached_at = now_ts();
    let mut refreshed = state
        .get_mut("leader_receiver")
        .and_then(Value::as_object_mut)
        .is_some_and(|receiver| {
            refresh_receiver_observation(
                receiver,
                observed,
                observed_endpoint,
                attached_at.as_str(),
                claim_target,
            )
        });
    if let Some(team_key) = team_key {
        refreshed |= state
            .get_mut("teams")
            .and_then(|teams| teams.get_mut(team_key))
            .and_then(|entry| entry.get_mut("leader_receiver"))
            .and_then(Value::as_object_mut)
            .is_some_and(|receiver| {
                refresh_receiver_observation(
                    receiver,
                    observed,
                    observed_endpoint,
                    attached_at.as_str(),
                    claim_target,
                )
            });
    }
    refreshed
}

fn refresh_receiver_observation(
    receiver: &mut serde_json::Map<String, Value>,
    observed: &PaneInfo,
    observed_endpoint: Option<&str>,
    attached_at: &str,
    claim_target: Option<&LeaderClaimTarget>,
) -> bool {
    let before = Value::Object(receiver.clone());
    // Refresh the whole address; stale alternate locators otherwise outrank tmux_socket.
    for key in ["native_endpoint", "tmux_endpoint", "app_server", "transport_kind"] {
        receiver.remove(key);
    }
    receiver.insert("mode".to_string(), json!("direct_tmux"));
    receiver.insert("pane_id".to_string(), json!(observed.pane_id.as_str()));
    receiver.insert("pane".to_string(), json!(observed.pane_id.as_str()));
    receiver.insert("status".to_string(), json!("attached"));
    crate::lifecycle::carrier::record(receiver, observed.pane_pid);
    if let Some(target) = claim_target {
        receiver.insert("provider".to_string(), json!(target.provider));
        receiver.insert("provider_attribution".to_string(), json!(target.attribution));
    }
    receiver.insert(
        "session_name".to_string(),
        Value::String(observed.session.as_str().to_string()),
    );
    receiver.insert(
        "window_index".to_string(),
        observed
            .window_index
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    receiver.insert(
        "window_name".to_string(),
        observed
            .window_name
            .as_ref()
            .map(|value| Value::String(value.as_str().to_string()))
            .unwrap_or(Value::Null),
    );
    receiver.insert(
        "pane_index".to_string(),
        observed
            .pane_index
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    receiver.insert(
        "pane_tty".to_string(),
        observed
            .tty
            .as_ref()
            .map(|value| Value::String(value.clone()))
            .unwrap_or(Value::Null),
    );
    receiver.insert(
        "pane_current_command".to_string(),
        observed
            .current_command
            .as_ref()
            .map(|value| Value::String(value.clone()))
            .unwrap_or(Value::Null),
    );
    receiver.insert(
        "fingerprint".to_string(),
        Value::String(receiver_fingerprint(observed)),
    );
    if let Some(endpoint) = observed_endpoint.filter(|value| !value.is_empty()) {
        receiver.insert(
            "tmux_socket".to_string(),
            Value::String(endpoint.to_string()),
        );
    }
    if let Some(target) = claim_target.filter(|target| target.scope_authority.is_some()) {
        receiver.insert(
            "scope_authority".to_string(),
            Value::String(target.scope_authority.clone().unwrap_or_default()),
        );
        receiver.insert(
            "authorized_team_workspace".to_string(),
            Value::String(
                target
                    .authorized_team_workspace
                    .as_deref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
        );
        receiver.insert(
            "binding_nonce".to_string(),
            Value::String(target.binding_nonce.clone().unwrap_or_default()),
        );
    }
    receiver.insert(
        "attached_at".to_string(),
        Value::String(attached_at.to_string()),
    );
    Value::Object(receiver.clone()) != before
}

fn make_owner(
    provider: Provider,
    pane: &NonEmptyPaneId,
    identity: &super::LeaderIdentity,
    epoch: OwnerEpoch,
) -> TeamOwner {
    TeamOwner {
        pane_id: pane.as_pane_id().clone(),
        provider,
        provider_attribution: None,
        machine_fingerprint: identity.machine_fingerprint.clone(),
        leader_session_uuid: Some(identity.leader_session_uuid.clone()),
        owner_epoch: epoch,
        claimed_at: now_ts(),
        claimed_via: ClaimedVia::ClaimLeader,
        os_user: Some(
            std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_default(),
        ),
    }
}

/// Stage 3a (identity-boundary unified plan, architect direction 2026-06-23)
/// and Stage 3 owner persist fix (architect direction 2026-06-24): route the
/// in-memory binding write through the `state::ownership` API. The
/// canonical team_key is derived from `active_team_key` first (the explicit
/// scope set by `project_top_level_view` when an explicit team was passed
/// to claim-leader) and only falls back to `team_state_key(state)` for the
/// legacy unscoped flow. Without the `active_team_key` preference, an
/// explicit `claim-leader --team alpha` whose projected state was emptied
/// of team_dir/session_name would derive "current" and write the owner to
/// `teams.current`, while `save_claim_team_scoped_state` expected
/// `teams.alpha` — the S3-OWNER-001 persistence loss shape.
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn write_binding_to_state(
    state: &mut Value,
    receiver: &LeaderReceiver,
    owner: &TeamOwner,
) -> Result<(), LeaderError> {
    if !state.is_object() {
        *state = json!({});
    }
    if !state.is_object() {
        return Err(LeaderError::Validation(
            "state root is not an object".to_string(),
        ));
    }
    let team_key = canonical_owner_write_key(state);
    let record = crate::state::ownership::OwnershipWrite::new()
        .with_leader_receiver(tmux_receiver_value(receiver)?)
        .with_team_owner(serde_json::to_value(owner)?)
        .with_owner_epoch(owner.owner_epoch.0);
    crate::state::ownership::write_owner(state, &team_key, record);
    Ok(())
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn write_receiver_to_state(
    state: &mut Value,
    receiver: &LeaderReceiver,
) -> Result<(), LeaderError> {
    if !state.is_object() {
        *state = json!({});
    }
    if !state.is_object() {
        return Err(LeaderError::Validation(
            "state root is not an object".to_string(),
        ));
    }
    let team_key = canonical_owner_write_key(state);
    let record = crate::state::ownership::OwnershipWrite::new()
        .with_leader_receiver(tmux_receiver_value(receiver)?);
    crate::state::ownership::write_owner(state, &team_key, record);
    Ok(())
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn tmux_receiver_value(receiver: &LeaderReceiver) -> Result<Value, LeaderError> {
    Ok(write_leader_receiver_transport(
        serde_json::to_value(receiver)?,
        "direct_tmux",
    ))
}

fn app_server_receiver_value(
    binding: &crate::codex_app_server::AppServerBinding,
    epoch: OwnerEpoch,
) -> Value {
    write_leader_receiver_transport(
        json!({
            "status": "attached",
            "provider": "codex",
            "owner_epoch": epoch.0,
            "app_server": {
                "socket": binding.socket,
                "thread_id": binding.thread_id,
                "session_id": binding.session_id,
                "cwd": binding.cwd,
                "cli_version": binding.cli_version,
                "bound_at": binding.bound_at,
                "source": "app-server"
            }
        }),
        "codex_app_server",
    )
}

fn app_server_owner_value(epoch: OwnerEpoch) -> Value {
    json!({
        "provider": "codex",
        "transport_kind": "codex_app_server",
        "owner_epoch": epoch.0,
        "claimed_at": now_ts(),
        "claimed_via": "attach-app-server-leader",
        "os_user": std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default(),
    })
}

fn write_leader_receiver_transport(mut receiver: Value, transport_kind: &str) -> Value {
    if let Some(obj) = receiver.as_object_mut() {
        obj.insert("mode".to_string(), json!(transport_kind));
        match transport_kind {
            "codex_app_server" => {
                obj.insert("transport_kind".to_string(), json!(transport_kind));
                for legacy in [
                    "pane_id",
                    "tmux_socket",
                    "session_name",
                    "window_index",
                    "window_name",
                    "pane_index",
                    "pane_tty",
                    "pane_current_command",
                    "fingerprint",
                    "leader_session_uuid",
                    "attached_at",
                    "discovery",
                    "requested_provider",
                    "warning",
                ] {
                    obj.remove(legacy);
                }
            }
            "direct_tmux" => {
                obj.remove("app_server");
                obj.remove("transport_kind");
            }
            _ => {}
        }
    }
    receiver
}

/// Stage 3 owner persist fix (architect direction 2026-06-24): determine
/// the canonical team_key for an in-memory ownership write. When the state
/// carries an `active_team_key` (set by `project_top_level_view` whenever
/// an explicit team was scoped into the claim path), trust it — that's the
/// requested team that `save_claim_team_scoped_state` will read back. Only
/// fall back to `team_state_key(state)` for the legacy unscoped flow where
/// the writer must derive team identity from session/dir/spec_path fields.
fn canonical_owner_write_key(state: &Value) -> String {
    if let Some(active) = state
        .get("active_team_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
    {
        return active.to_string();
    }
    crate::state::projection::team_state_key(state)
}

fn state_receiver(state: &Value) -> Option<LeaderReceiver> {
    state
        .get("leader_receiver")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
}

fn state_owner(state: &Value) -> Option<TeamOwner> {
    state
        .get("team_owner")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// `_write_lease_dual_state` — Foundation-0 F0-2: the historical dual
/// write to the legacy per-session snapshot has been retired
/// (`.team/artifacts/foundation-0-slice-design.md` §§4-5). This helper
/// now persists ONLY the canonical root state; retaining the public
/// name for 0.5.x call-site stability. The B0 legacy snapshot is
/// diagnostic-only via `lifecycle::save_team_runtime_snapshot`.
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn write_lease_dual_state_with_expected(
    workspace: &Path,
    state: &Value,
    expected_owner: &Value,
    expected_receiver: &Value,
) -> Result<Option<super::registry::RegistryWriteReceipt>, LeaderError> {
    let team_key = canonical_owner_write_key(state);
    publish_binding(workspace, state, &team_key,
        crate::state::repository::StateWriteIntent::ClaimLeaderFreshCaller {
            team_key: team_key.as_str(), expected_owner, expected_receiver,
        })
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub fn write_lease_dual_state(workspace: &Path, state: &Value) -> Result<(), LeaderError> {
    // 0.5.42 S1b (s1b-writer-cluster-locate.md §4.4): terminal root
    // save routes through `StateRepository` with the `ClaimLeader`
    // intent. Dispatch is byte-identical to the old
    // `save_runtime_state` helper (see
    // `state/repository.rs:ClaimLeader => helper_write_root`), so the
    // full lease writer cluster (attach_leader / attach_app_server /
    // attach_leader_to_state / claim_lease_no_incident_with_target /
    // rediscover) keeps its persist/merge/CAS/readback semantics.
    // Public signature/error mapping preserved for caller stability.
    // Repository does NOT compute owner_epoch, re-run convergence,
    // emit ownership events, or acquire a second lease lock — the
    // caller still owns all of that.
    let team_key = canonical_owner_write_key(state);
    publish_binding(workspace, state, &team_key,
        crate::state::repository::StateWriteIntent::ClaimLeader { team_key: team_key.as_str() }).map(|_| ())
}

/// Retire the positively owned legacy writer before publishing a new receiver.
/// The registry is derived from the committed tuple, never a partial candidate.
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn publish_binding(
    workspace: &Path,
    state: &Value,
    team_key: &str,
    intent: crate::state::repository::StateWriteIntent<'_>,
) -> Result<Option<super::registry::RegistryWriteReceipt>, LeaderError> {
    commit_binding(workspace, state, intent)?;
    Ok(super::registry::register_binding_from_state_best_effort(
        workspace, Some(team_key), "claim-leader",
    ).and_then(|outcome| outcome.receipt))
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn commit_binding(
    workspace: &Path,
    state: &Value,
    intent: crate::state::repository::StateWriteIntent<'_>,
) -> Result<(), LeaderError> {
    crate::coordinator::retire_legacy_coordinator(workspace)
        .map_err(|error| LeaderError::Start(format!("legacy coordinator retirement failed: {error}")))?;
    crate::state::repository::StateRepository::new(workspace).save(intent, state)?;
    Ok(())
}

pub(crate) fn vacant(state: &Value) -> bool {
    if state["team_owner"].is_null() && state["leader_receiver"].is_null() { return true; }
    matches!(observed_bound_leader_live(state), Ok(Some(false)))
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn claim_node(selected: &crate::state::selector::SelectedTeam, confirm: bool) -> Result<Value, LeaderError> {
    let state = &selected.state;
    let team = &selected.team_key;
    let mut epoch = state["owner_epoch"].as_u64().or_else(|| state["team_owner"]["owner_epoch"].as_u64()).unwrap_or(0);
    use crate::state::node_owner::{attached, holder, is_node};
    let old = &state["team_owner"];
    let node = is_node(old) && (attached(state)
        || state["leader_receiver"].is_null() && state["status"] == "shutdown");
    let requested = holder(team);
    let changed = requested.is_some_and(|id| old["holder"] != id);
    let takeover = node && changed && !old["holder"].is_null();
    let mut record = old.clone();
    if !attached(state) || changed {
        if !confirm && (takeover || !node && !vacant(state)) {
            return Ok(json!({"ok":false,"status":"refused","reason":"force_confirm_required",
                "team":team,"action":crate::state::node_owner::mismatch(&selected.run_workspace, team)["action"]}));
        }
        if !node || takeover { epoch += 1; }
        let mut next = state.clone();
        crate::state::ownership::write_node_owner(&mut next, team, epoch);
        record = next["teams"][team]["team_owner"].clone();
        let intent = crate::state::repository::StateWriteIntent::ScopedClaimLeaderFreshCaller {
            team_key:team, expected_owner:&state["team_owner"], expected_receiver:&state["leader_receiver"],
        };
        // Retire only the old discovery entry; a later winning claim may
        // publish a new pane while this commit is returning.
        let old_index = super::registry::registry_dir().and_then(|dir| {
            let hash = super::registry::workspace_hash(&selected.run_workspace);
            let path = dir.join(format!("{hash}__{team}.json"));
            let bytes = std::fs::read(&path).ok()?;
            Some(super::registry::RegistryWriteReceipt { path, bytes })
        });
        commit_binding(&selected.run_workspace, &next, intent)?;
        if let Some(entry) = old_index {
            let _ = super::registry::restore_entry_if_current_matches(&entry, None);
        }
    }
    Ok(json!({"ok":true,"status":"claimed","team":team,"owner_epoch":epoch,
        "team_owner":record,"leader_receiver":record}))
}

fn apply_launch_metadata(state: &mut Value, team_key: &str, metadata: Option<&Value>) {
    let Some(metadata) = metadata.and_then(Value::as_object) else { return };
    let mut receiver = state.get("teams").and_then(|teams| teams.get(team_key))
        .and_then(|team| team.get("leader_receiver"))
        .or_else(|| state.get("leader_receiver")).cloned().unwrap_or(json!({}));
    if let Some(receiver) = receiver.as_object_mut() {
        receiver.remove("native_session");
        receiver.remove("rollout_path");
        receiver.extend(metadata.clone());
        let binding = ["pane_id", "tmux_socket", "leader_session_uuid", "owner_epoch"]
            .map(|key| (key.to_string(), receiver.get(key).cloned().unwrap_or(Value::Null)));
        if let Some(native) = receiver.get_mut("native_session").and_then(Value::as_object_mut) {
            native.extend(binding);
        }
    }
    #[cfg(unix)]
    if crate::structured::managed(&receiver) {
        let owner = &mut state["teams"][team_key]["team_owner"];
        super::start::rpc::anchor_owner(owner, &receiver);
    }
    crate::state::ownership::write_owner(state, team_key,
        crate::state::ownership::OwnershipWrite::new().with_leader_receiver(receiver));
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn write_claim_state(
    workspace: &Path,
    state: &Value,
    scoped_team: Option<&str>,
    team_key: Option<&str>,
    expected: Option<(&Value, &Value)>,
) -> Result<Option<super::registry::RegistryWriteReceipt>, LeaderError> {
    if let Some(team) = scoped_team {
        save_claim_team_scoped_state(workspace, state, team, expected)
    } else {
        let _ = team_key;
        match expected {
            Some((owner, receiver)) => write_lease_dual_state_with_expected(workspace, state, owner, receiver),
            None => {
                let key = canonical_owner_write_key(state);
                publish_binding(workspace, state, &key,
                    crate::state::repository::StateWriteIntent::ClaimLeader { team_key: &key })
            }
        }
    }
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn save_claim_team_scoped_state(
    workspace: &Path,
    state: &Value,
    target_key: &str,
    expected: Option<(&Value, &Value)>,
) -> Result<Option<super::registry::RegistryWriteReceipt>, LeaderError> {
    let existing = crate::state::persist::load_runtime_state_without_migrations(workspace)?;
    let mut teams = existing
        .get("teams")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let had_existing_teams = !teams.is_empty();
    if existing
        .get("session_name")
        .and_then(Value::as_str)
        .is_some_and(|session| !session.is_empty())
    {
        let existing_key = crate::state::projection::team_state_key(&existing);
        teams
            .entry(existing_key)
            .or_insert_with(|| crate::state::projection::compact_team_state(&existing));
    }
    // Stage 3 owner persist fix (architect direction 2026-06-24,
    // .team/artifacts/stage3-owner-persist-fix.md): after Stage 3d removed
    // top-level dual-write, the canonical ownership record lives ONLY at
    // `state.teams[target_key].{team_owner, leader_receiver, owner_epoch}`.
    // `compact_team_state(state)` strips the `teams` key entirely — that
    // dropped the just-written nested ownership record on disk. Use the
    // preserving helper so the canonical fields survive the compaction.
    teams.insert(
        target_key.to_string(),
        compact_team_state_preserving_claim_fields(state, target_key),
    );
    let existing_primary_key = existing
        .get("session_name")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty())
        .map(|_| crate::state::projection::team_state_key(&existing));
    let existing_active_key = existing.get("active_team_key").and_then(Value::as_str);
    let updates_active_team = existing_active_key == Some(target_key);
    let writes_endpoint_convergence = state
        .get("topology_convergence")
        .and_then(|marker| marker.get("status"))
        .and_then(Value::as_str)
        == Some("converged");
    let mut merged = if existing_primary_key
        .as_deref()
        .map_or(!had_existing_teams, |key| key == target_key)
        || updates_active_team
        || writes_endpoint_convergence
    {
        value_object(state)
    } else {
        value_object(&existing)
    };
    // Stage 3 top-level cleanup (architect direction 2026-06-24,
    // .team/artifacts/stage3-toplevel-cleanup-fix.md + stage3-save-strip-fix.md):
    // the legacy top-level owner copy loop is gone; the canonical-aware
    // strip is now performed at the persistence boundary
    // (`state::persist::save_runtime_state_with_merge_exceptions`), which
    // every save_runtime_state* path funnels through. This per-call-site
    // strip call has been removed — the save output handles cleanup
    // uniformly for claim / restart / shutdown / start-agent / stop-agent
    // / coordinator tick / promote sibling. `had_existing_teams` /
    // primary/active key computations are retained as dead writes only
    // via _ binding — they no longer gate any owner promote.
    let _ = (
        had_existing_teams,
        existing_primary_key,
        existing_active_key,
        writes_endpoint_convergence,
    );
    merged.insert("teams".to_string(), Value::Object(teams));
    // 0.5.42 S1b (s1b-writer-cluster-locate.md §4.4): only the
    // terminal save routes through `StateRepository`; the entire
    // load/merge/compact block above stays in place — repository is a
    // writer facade, not a projection assembler.
    let intent = match expected {
        Some((expected_owner, expected_receiver)) => crate::state::repository::StateWriteIntent::ScopedClaimLeaderFreshCaller {
            team_key: target_key, expected_owner, expected_receiver,
        },
        None => crate::state::repository::StateWriteIntent::ClaimLeader { team_key: target_key },
    };
    publish_binding(workspace, &Value::Object(merged), target_key, intent)
}

fn value_object(value: &Value) -> serde_json::Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// Stage 3 owner persist fix (architect direction 2026-06-24,
/// .team/artifacts/stage3-owner-persist-fix.md): build the per-team
/// snapshot used by `save_claim_team_scoped_state` so the canonical
/// `teams.<target_key>.{team_owner, leader_receiver, owner_epoch}` record
/// survives the `compact_team_state` strip. Without this helper the
/// claim-leader save loses the just-written nested ownership record (the
/// S3-OWNER-001 evidence shape: `persisted_owner_locations=[]`).
///
/// Behaviour:
/// - Start from the existing `compact_team_state(state)` (strips `teams`).
/// - Look up `state.teams[target_key].{team_owner, leader_receiver, owner_epoch}`
///   and copy each present field into the compacted entry.
/// - Top-level owner fields stay UNTOUCHED — Stage 3d's canonical-only
///   shape is preserved on disk.
fn compact_team_state_preserving_claim_fields(state: &Value, target_key: &str) -> Value {
    let mut entry = crate::state::projection::compact_team_state(state);
    let Some(entry_obj) = entry.as_object_mut() else {
        return entry;
    };
    let Some(owner_obj) = state
        .get("teams")
        .and_then(Value::as_object)
        .and_then(|teams| teams.get(target_key))
        .and_then(Value::as_object)
    else {
        return entry;
    };
    for key in [
        "team_owner",
        "leader_receiver",
        "owner_epoch",
        "tmux_endpoint",
        "tmux_socket",
        "tmux_socket_source",
        "topology_convergence",
    ] {
        if let Some(value) = owner_obj.get(key) {
            entry_obj.insert(key.to_string(), value.clone());
        }
    }
    entry
}

/// Foundation-0 F0-2: reader for legacy per-session snapshot vs
/// canonical root state. Diagnostic-only after the dual-write retirement
/// (`.team/artifacts/foundation-0-slice-design.md` §§4-5); product
/// authority code never consults this — it exists so `status`/`diagnose`
/// can surface `legacy_snapshot_stale` when the on-disk sidecar has
/// drifted. Every touch of the legacy path constants below is marked
/// `B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ` so the RED3 grep guard admits
/// them as documented exceptions.
type BP = Path;
type BJ = Value;
type BF = PathBuf;
type B0 = Result<Option<Value>, LeaderError>;

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub fn detect_dual_state_divergence(w: &BP, s: &BJ) -> B0 /* B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ */ {
    let workspace = w;
    let state = s;
    let Some(session_name) = state.get("session_name").and_then(Value::as_str) else {
        return Ok(None);
    };
    let snap_path = readable_team_snapshot_path(workspace, session_name); // B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ: diagnostic legacy-shape path lookup.
    if !snap_path.exists() {
        return Ok(None);
    }
    let snap: Value = serde_json::from_str(&std::fs::read_to_string(snap_path)?)?;
    let workspace_owner_pane = get_path_str(state, &["team_owner", "pane_id"]);
    let team_owner_pane = get_path_str(&snap, &["team_owner", "pane_id"]);
    let workspace_owner_uuid = get_path_str(state, &["team_owner", "leader_session_uuid"]);
    let team_owner_uuid = get_path_str(&snap, &["team_owner", "leader_session_uuid"]);
    let workspace_receiver_pane = get_path_str(state, &["leader_receiver", "pane_id"]);
    let team_receiver_pane = get_path_str(&snap, &["leader_receiver", "pane_id"]);
    let workspace_epoch = get_path_u64(state, &["team_owner", "owner_epoch"])
        .or_else(|| get_path_u64(state, &["leader_receiver", "owner_epoch"]));
    let team_epoch = get_path_u64(&snap, &["team_owner", "owner_epoch"])
        .or_else(|| get_path_u64(&snap, &["leader_receiver", "owner_epoch"]));
    let workspace_agent_bindings = agent_binding_summary(state);
    let team_agent_bindings = agent_binding_summary(&snap);
    let diverged = workspace_owner_pane != team_owner_pane
        || workspace_owner_uuid != team_owner_uuid
        || workspace_receiver_pane != team_receiver_pane
        || workspace_epoch != team_epoch
        || workspace_agent_bindings != team_agent_bindings;
    if !diverged {
        return Ok(None);
    }
    Ok(Some(json!({
        "workspace_owner_pane": workspace_owner_pane,
        "team_owner_pane": team_owner_pane,
        "workspace_owner_uuid": workspace_owner_uuid,
        "team_owner_uuid": team_owner_uuid,
        "workspace_receiver_pane": workspace_receiver_pane,
        "team_receiver_pane": team_receiver_pane,
        "workspace_owner_epoch": workspace_epoch,
        "team_owner_epoch": team_epoch,
        "workspace_agent_bindings": workspace_agent_bindings,
        "team_agent_bindings": team_agent_bindings,
        "_legacy_snapshot_stale": true,
    })))
}

fn agent_binding_summary(state: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let Some(agents) = state.get("agents").and_then(Value::as_object) else {
        return Value::Object(out);
    };
    for (agent_id, agent) in agents {
        let mut binding = serde_json::Map::new();
        for key in [
            "pane_id",
            "pane_pid",
            "pane_birth_identity",
            "tmux_endpoint",
            "tmux_socket",
            "window",
            "window_name",
        ] {
            if let Some(value) = agent.get(key) {
                binding.insert(key.to_string(), value.clone());
            }
        }
        if !binding.is_empty() {
            out.insert(agent_id.clone(), Value::Object(binding));
        }
    }
    Value::Object(out)
}

fn readable_team_snapshot_path(w: &BP, n: &str) -> BF /* B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ */ {
    let workspace = w;
    let session_name = n;
    let safe_path = crate::lifecycle::helpers::team_snapshot_path(workspace, session_name); // B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ: reuses helpers safe legacy path.
    if safe_path.exists() {
        return safe_path;
    }
    // Raw legacy `runtime/teams` fallback for pre-safe-shape snapshots. // B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ
    let legacy_dir = "teams"; // B0_DIAGNOSTIC_LEGACY_SNAPSHOT_READ
    crate::model::paths::runtime_dir(workspace)
        .join(legacy_dir)
        .join(session_name)
        .join("state.json")
}

#[cfg(test)]
use crate::hermetic as lease_hermetic;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_convergence_invalidates_legacy_panes_not_native_seats() {
        let workspace = std::env::temp_dir().join("ta-mpp-claim-owner");
        let mut state = json!({"session_name":"team-current","agents": {
            "legacy":{"pane_id":"%1","pane_pid":123,"session_id":"keep"},
            "native":{"runtime_family":"contract","pane_id":"%2","pane_pid":456}
        }});
        invalidate_worker_endpoint_bindings(&mut state, workspace.as_path(), "current");
        assert_eq!(state["session_name"], crate::compiler::default_session_name(workspace.as_path(), "current"));
        assert!(state["agents"]["legacy"].get("pane_id").is_none());
        assert_eq!(state["agents"]["legacy"]["pane_pid"], 123);
        assert_eq!(state["agents"]["legacy"]["session_id"], "keep");
        assert_eq!(state["agents"]["native"]["pane_id"], "%2");
    }

    fn observed_pane() -> PaneInfo {
        PaneInfo {
            pane_id: PaneId::new("%7"),
            session: crate::transport::SessionName::new("new-session"),
            window_index: Some(3),
            window_name: Some(crate::transport::WindowName::new("new-window")),
            pane_index: Some(1),
            tty: Some("/dev/ttys007".to_string()),
            current_command: Some("codex".to_string()),
            current_path: None,
            active: true,
            pane_pid: Some(700),
            leader_env: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn already_bound_refresh_updates_observations_without_reclaiming() {
        let mut state = json!({
            "leader_receiver": {
                "status": "attached",
                "pane_id": "%7",
                "owner_epoch": 10,
                "owner_agent_id": "leader",
                "session_name": "old-session",
                "pane_tty": "/dev/old",
                "attached_at": "2026-01-01T00:00:00Z"
            },
            "teams": {"team-a": {"leader_receiver": {
                "status": "attached",
                "pane_id": "%7",
                "owner_epoch": 10,
                "owner_agent_id": "leader",
                "session_name": "old-session",
                "pane_tty": "/dev/old",
                "attached_at": "2026-01-01T00:00:00Z"
            }}}
        });

        assert!(refresh_already_bound_receiver_observation(
            &mut state,
            &observed_pane(),
            Some("/tmp/team-agent-live.sock"),
            Some("team-a"),
            None,
        ));
        let receiver = &state["leader_receiver"];
        assert_eq!(receiver["owner_epoch"], json!(10));
        assert_eq!(receiver["owner_agent_id"], json!("leader"));
        assert_eq!(receiver["session_name"], json!("new-session"));
        assert_eq!(receiver["window_name"], json!("new-window"));
        assert_eq!(receiver["pane_tty"], json!("/dev/ttys007"));
        assert_eq!(receiver["tmux_socket"], json!("/tmp/team-agent-live.sock"));
        assert_ne!(receiver["attached_at"], json!("2026-01-01T00:00:00Z"));
        assert_eq!(
            state["teams"]["team-a"]["leader_receiver"]["session_name"],
            json!("new-session")
        );
        assert_eq!(
            state["teams"]["team-a"]["leader_receiver"]["owner_epoch"],
            json!(10)
        );
    }

    #[test]
    fn already_bound_explicit_claim_persists_cross_workspace_authority() {
        let mut state = json!({
            "leader_receiver": {"status": "attached", "pane_id": "%7"},
            "teams": {"team-a": {"leader_receiver": {
                "status": "attached", "pane_id": "%7"
            }}}
        });
        let target = LeaderClaimTarget {
            provider: Provider::Codex,
            attribution: ProviderAttribution::Attributed,
            leader_session_uuid: None,
            pane_info: Some(observed_pane()),
            endpoint: Some("/tmp/team-agent-live.sock".to_string()),
            scope_authority: Some("explicit_claim".to_string()),
            authorized_team_workspace: Some(PathBuf::from("/tmp/workspace-a")),
            binding_nonce: Some("nonce-7".to_string()),
        };

        assert!(refresh_already_bound_receiver_observation(
            &mut state,
            &observed_pane(),
            Some("/tmp/team-agent-live.sock"),
            Some("team-a"),
            Some(&target),
        ));
        for receiver in [
            &state["leader_receiver"],
            &state["teams"]["team-a"]["leader_receiver"],
        ] {
            assert_eq!(receiver["scope_authority"], json!("explicit_claim"));
            assert_eq!(
                receiver["authorized_team_workspace"],
                json!("/tmp/workspace-a")
            );
            assert_eq!(receiver["binding_nonce"], json!("nonce-7"));
        }
    }

    #[test]
    fn pane_binding_nonce_rotates_per_explicit_claim() {
        let workspace = Path::new("/tmp/workspace-a");
        let endpoint = "/tmp/team-agent-live.sock";
        let pane = PaneId::new("%7");
        let first = next_pane_binding_nonce(workspace, endpoint, &pane);
        let second = next_pane_binding_nonce(workspace, endpoint, &pane);
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn explicit_claim_generates_nonce_only_when_live_nonce_is_missing() {
        let workspace = Path::new("/tmp/workspace-a");
        let endpoint = "/tmp/team-agent-live.sock";
        let pane = PaneId::new("%7");
        let generated = pane_binding_nonce_for_claim(workspace, endpoint, &pane, None);
        assert_eq!(generated.len(), 32);
        assert!(generated.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(
            pane_binding_nonce_for_claim(workspace, endpoint, &pane, Some("live-nonce")),
            "live-nonce"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn claim_authority_preserves_recorded_absolute_observation() -> crate::TestResult {
        let env = super::lease_hermetic::HermeticTestEnv::enter("recorded-endpoint");
        env.scrub_tmux();
        let directory = env.workspace("project");
        let workspace = directory.as_path();
        let endpoint = workspace.join("seat.sock");
        let absolute = endpoint.to_str().ok_or("UTF-8 path")?;
        let state = json!({
            "leader_receiver": {"pane_id": "%9", "tmux_socket": absolute}
        });
        let pane = observed_pane();
        let targets = vec![
            ClaimLeaderTargetCandidate {
                info: pane.clone(),
                endpoint: Some(crate::tmux_backend::socket_name_for_workspace(workspace)),
            },
            ClaimLeaderTargetCandidate {
                info: pane,
                endpoint: Some(absolute.to_string()),
            },
        ];

        assert_eq!(
            authoritative_observed_endpoint(workspace, &state, &targets, &targets[0]).as_deref(),
            Some(absolute)
        );
        Ok(())
    }

    fn grant_state(endpoint: &str, nonce: &str, epoch: u64, provider: &str) -> Value {
        json!({
            "team_owner": {
                "pane_id": "%1",
                "provider": provider,
                "owner_epoch": epoch
            },
            "leader_receiver": {
                "status": "attached",
                "pane_id": "%1",
                "provider": provider,
                "owner_epoch": epoch,
                "tmux_socket": endpoint,
                "scope_authority": "fresh_caller",
                "authorized_team_workspace": "/tmp/grant-ws",
                "binding_nonce": nonce
            }
        })
    }

    fn grant_pane(nonce: &str) -> PaneInfo {
        let mut leader_env = std::collections::BTreeMap::new();
        leader_env.insert(
            crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY.to_string(),
            nonce.to_string(),
        );
        PaneInfo {
            pane_id: PaneId::new("%1"),
            session: crate::transport::SessionName::new("s"),
            window_index: None,
            window_name: None,
            pane_index: None,
            tty: None,
            current_command: Some("codex".to_string()),
            current_path: Some(PathBuf::from("/tmp/grant-ws")),
            active: true,
            pane_pid: None,
            leader_env,
        }
    }


    #[test]
    #[serial_test::serial(env)]
    fn actual_claim_caller_does_not_require_window_focus() {
        let mut pane = grant_pane("n1");
        pane.active = false;
        pane.pane_pid = Some(std::process::id());
        assert_eq!(crate::leader::attribute_pane_provider(&pane), Some(Provider::Codex));
        let workspace = Path::new("/tmp/grant-ws");
        let state = grant_state("/tmp/other.sock", "n1", 2, "codex");
        let targets = vec![
            ClaimLeaderTargetCandidate {info: pane.clone(), endpoint: Some("/tmp/actual.sock".into())},
            ClaimLeaderTargetCandidate {info: pane, endpoint: Some("/tmp/other.sock".into())},
        ];
        let previous = std::env::var("TMUX").ok();
        std::env::set_var("TMUX", "/tmp/actual.sock,1,0");
        let endpoint =
            select_claim_authority(workspace, &state, &targets, "%1").and_then(|target| {
                authoritative_observed_endpoint(workspace, &state, &targets, target)
            });
        match previous {
            Some(value) => std::env::set_var("TMUX", value),
            None => std::env::remove_var("TMUX"),
        }
        assert_eq!(endpoint.as_deref(), Some("/tmp/actual.sock"));
    }







}
