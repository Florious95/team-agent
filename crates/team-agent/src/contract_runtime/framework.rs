//! Shared-framework seams. Publish a native pane only with its private endpoint:
//! its `%0` must never be interpreted on the legacy workspace tmux server.
use super::{
    backend::{self, Backend, BackendError},
    config,
};
use serde_json::{json, Value};
use std::path::Path;
use team_agent_contract::contract::types::SeatId;
use team_agent_contract::host::process::{sample_process, ProcessState};
use team_agent_contract::orchestration::{
    store::{Outcome, SeatStatus},
};

pub fn is_contract(agent: &Value) -> bool {
    // Provider names select new launches, not the backend of an existing seat.
    // Explicit (even incomplete) native authority must still fail closed there.
    agent["runtime_family"] == "contract"
        || agent.get("contract_scope").is_some()
        || agent.get("contract_instance").is_some()
}

pub fn has_contract(state: &Value) -> bool {
    state
        .get("agents")
        .and_then(Value::as_object)
        .is_some_and(|agents| agents.values().any(is_contract))
}
pub fn only_contract(state: &Value) -> bool {
    state
        .get("agents")
        .and_then(Value::as_object)
        .is_some_and(|agents| !agents.is_empty() && agents.values().all(is_contract))
}
/// Unsupported lifecycle operations must stop before the legacy provider enum
/// can turn an unknown native seat into its historical Codex fallback.
pub fn require_legacy_lifecycle(
    workspace: &Path,
    team: Option<&str>,
    agent: Option<&str>,
    operation: &str,
) -> Result<(), crate::cli::CliError> {
    let Ok(selected) = crate::state::selector::resolve_active_team_readonly(
        workspace,
        team,
        crate::state::selector::SelectorMode::RuntimeOnly,
    ) else {
        return Ok(());
    };
    let row = agent.and_then(|id| selected.state.get("agents").and_then(|agents| agents.get(id)));
    // A pre-upgrade legacy Cursor, Codex or Grok seat has no engine left; only teardown is admitted.
    let teardown = matches!(operation, "stop-agent" | "remove-agent");
    if let Some(retired) = row
        .and_then(|row| row.get("provider"))
        .and_then(Value::as_str)
        .filter(|provider| !teardown && crate::provider::wire::is_retired_provider(provider))
    {
        return Err(crate::cli::CliError::Runtime(
            crate::provider::wire::retired_provider_error(retired).into(),
        ));
    }
    let selected_native = match agent {
        Some(_) => row.is_some_and(is_contract),
        None => has_contract(&selected.state),
    };
    // A recorded legacy seat is torn down on its own runtime even when its role
    // document now declares a contract leaf (`cursor_agent` before the upgrade).
    let configured_native = !(teardown && row.is_some())
        && selected
        .state
        .get("team_dir")
        .and_then(Value::as_str)
        .and_then(|directory| {
            team_config(
                &selected.run_workspace,
                Path::new(directory),
                &selected.team_key,
                agent,
            )
            .ok()
            .flatten()
        })
        .is_some_and(|config| match agent {
            Some(id) => config.roles.iter().any(|role| role.id.as_str() == id),
            None => !config.roles.is_empty(),
        });
    if selected_native || configured_native {
        return Err(crate::cli::CliError::Runtime(format!("contract_capability_unverified: {operation} is not admitted for contract-native seats; no legacy fallback or fresh replacement was performed")));
    }
    Ok(())
}
pub fn team_config(
    workspace: &Path,
    directory: &Path,
    team: &str,
    seat: Option<&str>,
) -> Result<Option<config::TeamConfig>, config::ConfigError> {
    let args = crate::cli::QuickStartArgs {
        workspace: workspace.into(),
        agents_dir: directory.into(),
        name: None,
        team_id: Some(team.into()),
        yes: false,
        json: false,
        detail: false,
        backend: Some("tmux".into()),
    };
    let mut config = match seat {
        Some(seat) => config::read_seat(&args, seat),
        None => config::read_team(&args),
    }?;
    // Match recovery's saved-roster classification, including stopped seats
    // intentionally omitted from the replacement authority. Role documents
    // configure new launches; they cannot reroute already registered members.
    if let (Some(config), Ok(selected)) = (&mut config, crate::state::selector::resolve_active_team_readonly(
        workspace, Some(team), crate::state::selector::SelectorMode::RuntimeOnly,
    )) {
        retain_registered_routes(config, &selected.state);
    }
    Ok(config)
}
pub(crate) fn retain_registered_routes(config: &mut config::TeamConfig, state: &Value) {
    for member in &mut config.members {
        if let Some(row) = state.get("agents").and_then(|agents| agents.get(&member.id)) {
            member.runtime = if is_contract(row) { config::RuntimeFamily::Contract } else { config::RuntimeFamily::Legacy };
            if let Some(provider) = row.get("contract_provider").and_then(Value::as_str).or_else(|| row.get("provider").and_then(Value::as_str)) {
                member.provider = provider.into();
            }
        }
    }
}

pub fn start_role(
    workspace: &Path,
    directory: &Path,
    team: &str,
    id: &str,
) -> Result<(), crate::lifecycle::LifecycleError> {
    let result = super::commands::with_agent(workspace, Some(team), id, "start-role", |selected, seat| {
        let error = |error: String| crate::cli::CliError::Runtime(error);
        if directory.canonicalize()? != selected.team_dir.canonicalize()? {
            return Err(error("native role source changed while acquiring lifecycle ownership".into()));
        }
        start_new_seat(&selected.run_workspace, &selected.team_dir, &selected.team_key, seat)
            .map(|()| Value::Null)
    }).map_err(|e| crate::lifecycle::LifecycleError::Provider(e.to_string()))?;
    if result.is_none() {
        return Err(crate::lifecycle::LifecycleError::Provider("native startup scope/seat is not addressable; no legacy fallback".into()));
    }
    Ok(())
}

/// Start one configured contract role and publish its seat. The caller holds
/// the lifecycle lock (or owns the whole launch) and has seeded the state row.
pub(crate) fn start_configured(
    workspace: &Path,
    directory: &Path,
    team: &str,
    seat: &SeatId,
) -> Result<Value, crate::cli::CliError> {
    let error = |error: String| crate::cli::CliError::Runtime(error);
    let config = team_config(workspace, directory, team, Some(seat.as_str()))
        .map_err(|e| error(e.to_string()))?
        .ok_or_else(|| error("contract role no longer configured".into()))?;
    let role = config.roles.iter().find(|role| &role.id == seat)
        .ok_or_else(|| error(format!("contract role not found in {}", directory.join("agents").display())))?;
    start_role_config(workspace, team, role, &config.members)
}

/// Caller holds the seat lifecycle lock. Recovery supplies a validated frozen
/// role here rather than reinterpreting old provider aliases in editable sources.
pub(crate) fn start_role_config(
    workspace: &Path, team: &str, role: &config::RoleConfig, members: &[config::MemberRoute],
) -> Result<Value, crate::cli::CliError> {
    let error = |error: String| crate::cli::CliError::Runtime(error);
    let seat = &role.id;
    let (_, record) = backend::start(workspace, team, role, members)
        .map_err(|e| error(e.to_string()))?;
    if record.outcome != Outcome::Committed {
        return Err(error(format!("native startup seat={}: {}", seat.as_str(), backend::receipt_error(record))));
    }
    // Preserve each committed seat before a later discovery/spawn can fail.
    // A whole-batch error must never hide this generation's physical effects.
    super::commands::publish_at(workspace, team, seat, true)
}

/// add-agent owns a brand-new seat. If its start committed but publication
/// failed, stop that seat before the caller rolls its row back: a refused add
/// never leaves a running native process outside status/stop. An unpublished
/// spawn stays with its fenced receipt for explicit recovery.
pub(crate) fn start_new_seat(
    workspace: &Path,
    directory: &Path,
    team: &str,
    seat: &SeatId,
) -> Result<(), crate::cli::CliError> {
    let Err(error) = start_configured(workspace, directory, team, seat) else {
        return Ok(());
    };
    let started = Backend::open_readonly(workspace, team)
        .ok()
        .and_then(|backend| backend.store.seat(seat).ok().flatten())
        .is_some_and(|current| current.status != SeatStatus::Stopped && current.physical.is_some());
    if started {
        if let Err(stop) = backend::stop(workspace, team, seat) {
            return Err(crate::cli::CliError::Runtime(format!(
                "{error}; stopping the started native seat failed: {stop}"
            )));
        }
    }
    Err(error)
}

/// Recovery skips explicitly stopped seats. Their saved lifecycle intent is
/// still meaningful, but cannot conceal a seat, lease, or creation attempt in
/// the replacement authority, nor supply native ownership/session receipts.
pub(super) fn recovery_stopped(backend: &Backend, id: &SeatId, row: &Value) -> Result<bool, BackendError> {
    Ok(is_contract(row)
        && crate::state::projection::agent_explicit_stop(row)
        && backend.store.seat(id)?.is_none()
        && !backend.store.leased(id)?
        && backend.store.creation_receipt(id, None)?.is_none())
}

fn stopped_projection(id: &str, row: &Value) -> Value {
    json!({
        "agent_id":id,"provider":row["provider"].as_str().map(super::registry::seat_label),"runtime_family":"contract",
        "contract_provider":row.get("contract_provider").or_else(|| row.get("provider")),
        "status":"stopped","explicit_stop":true,"model":row.get("model"),
        "contract_instance":null,"session_id":null,"session_observation":"unobserved",
        "native_pane":null,"native_endpoint":null,"pane_id":null,"pane_pid":null,"pane_birth_identity":null,"spawned_at":null,
        "tmux_endpoint":null,"window":null,"session_name":null,
        "mcp_binding":"unverified","mcp_tools":{}
    })
}

pub fn project_seat(workspace: &Path, team: &str, id: &str) -> Result<Value, BackendError> {
    project_seat_with_row(workspace, team, id, None)
}

pub(crate) fn project_seat_with_row(
    workspace: &Path,
    team: &str,
    id: &str,
    row: Option<&Value>,
) -> Result<Value, BackendError> {
    let mut backend = match Backend::open_readonly(workspace, team) {
        Ok(backend) => backend,
        Err(error @ BackendError::AuthorityLost { .. }) => {
            if let Some(row) = row.filter(|row| row["status"].as_str() == Some("stopped")
                && crate::state::projection::agent_explicit_stop(row))
            {
                let selected = crate::state::selector::resolve_active_team_readonly(
                    workspace, Some(team), crate::state::selector::SelectorMode::RuntimeOnly,
                ).map_err(|error| std::io::Error::other(error.to_string()))?;
                let current = &selected.state["agents"][id];
                if current["status"].as_str() == Some("stopped")
                    && crate::state::projection::agent_explicit_stop(current)
                    && super::recovery::same_saved_carrier(current, row)
                    && super::recovery::preflight_stop_without_authority(&selected, id).is_ok_and(|absent| absent)
                {
                    let mut stopped = stopped_projection(id, row);
                    stopped["native_authority_lost"] = json!(true);
                    stopped["native_recovery_required"] = json!(true);
                    stopped["health"] = json!("unknown");
                    return Ok(stopped);
                }
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let seat_id = SeatId::new(id)?;
    let seat = backend.store.seat(&seat_id)?;
    if let Some(row) = row.filter(|_| seat.is_none()) {
        if recovery_stopped(&backend, &seat_id, row)? {
            return Ok(stopped_projection(id, row));
        }
    }
    let seat = seat.ok_or(BackendError::Metadata)?;
    let role = backend::read_role(&backend.binding, &seat.identity)?;
    if role.provider != seat.provider {
        return Err(BackendError::Metadata);
    }
    let carrier = seat.physical.as_ref().map(|target| &target.process.identity);
    #[cfg(unix)]
    let relay = team_agent_contract::providers::owned_relay_worker(seat.provider.as_str())
        .then(|| super::app_server::carrier(&seat))
        .flatten();
    #[cfg(not(unix))]
    let relay: Option<(u32, String, Value)> = None;
    let pane_pid = relay.as_ref().map(|v| v.0)
        .or_else(|| carrier.map(|p| p.pid));
    let pane_birth = relay.as_ref().map(|v| &v.1)
        .or_else(|| carrier.map(|p| &p.birth_identity));
    let alive = || seat.physical.as_ref().is_some_and(|t| sample_process(&t.process) == ProcessState::Alive);
    // Present only individually proven tools. A successful report_result
    // never turns send_message/get_team_status into invented discoveries.
    let mut observed = Vec::new();
    let mut binding_source = None;
    if super::registry::provider(seat.provider.as_str())?.uses_tool_roundtrips()
        && seat.session.is_some()
    {
        let protocol = super::pump::protocol(&mut backend, &seat, &team_agent_contract::host::clock::RealClock::new())?;
        if let team_agent_contract::contract::probe::ProbeOutcome::Observed(binding) = protocol.binding.outcome {
            binding_source = Some(format!("{:?}", binding.source));
            observed = binding.tools;
        }
    }
    let tools: serde_json::Map<String, Value> = [
        (team_agent_contract::contract::types::LogicalTool::SendMessage, "send_message"),
        (team_agent_contract::contract::types::LogicalTool::ReportResult, "report_result"),
        (team_agent_contract::contract::types::LogicalTool::GetTeamStatus, "get_team_status"),
    ].into_iter().map(|(tool, name)| (name.into(), json!(if observed.contains(&tool) { "observed" } else { "unknown" }))).collect();
    let binding_status = if observed.len() == 3 { "observed" } else if observed.is_empty() { "unverified" } else { "partial" };
    let unfinished = backend.store.unfinished()?;
    let needs_recovery = unfinished.iter().any(|record|
        record.outcome == Outcome::NeedsRecovery && (record.target.identity == seat.identity
            || record.parent.as_ref().is_some_and(|parent| parent.identity == seat.identity)));
    let status = match row.and_then(|_| backend::unfinished_stop_process(&seat, &unfinished)) {
        Some(ProcessState::Exited | ProcessState::Replaced) => "stopped",
        Some(_) => "unknown",
        None => runtime_status(seat.status, alive(), needs_recovery),
    };
    let (activity, health) = activity_status((status == "running")
        .then(|| backend::observe_activity(&backend.binding, &seat)).and_then(Result::ok).flatten());
    let session_warning = if seat.session.is_none() {
        backend.store.creation_receipt(&seat.identity.seat, Some(&seat.identity))?
            .filter(|receipt| receipt.outcome == team_agent_contract::orchestration::store::Outcome::Committed)
            .and_then(|receipt| receipt.failure)
    } else { None };
    let mut projected=json!({"agent_id":id,"provider":super::registry::seat_label(seat.provider.as_str()),
         "contract_provider":seat.provider,"status":status,"activity":activity,"health":health,"foreign_candidate":false,
         "candidate":"current", "action":null, "model":role.model,"effort":role.effort,
        "contract_prompt_sha256":team_agent_contract::host::digest_hex(role.prompt.sha256),
        "runtime_family":"contract","contract_scope":seat.identity.scope,"contract_instance":seat.identity.instance,
        "generation":seat.identity.generation,"owner_team_id":team,"team_key":team,
        "session_observation":if seat.session.is_some() { "observed" } else { "unobserved" },
        "session_warning":session_warning,"native_recovery_required":needs_recovery,
        "session_id":seat.session.as_ref().map(|session| &session.native_session),
        "native_endpoint":seat.endpoint,"native_pane":seat.pane,
        "pane_pid":pane_pid,"pane_birth_identity":pane_birth,
        "spawned_at":carrier.and_then(|process| crate::lifecycle::carrier::recorded_start_time(&process.birth_identity)).map(|time| time.to_rfc3339()),
        "pane_id":seat.pane,"tmux_endpoint":seat.endpoint,"window":null,"session_name":null,
        "mcp_binding":binding_status,"mcp_binding_source":binding_source,"mcp_tools":tools,
        "bootstrap_used":seat.bootstrap_used});
    if !role.cli_args.is_empty() { projected["cli_args"] = json!(role.cli_args); }
    if let Some((_,_,marker))=relay{projected[seat.provider.as_str()]=marker;}
    #[cfg(unix)]
    super::app_server::project_model(&seat, &role.model, &mut projected);
    Ok(projected)
}

fn runtime_status(status: SeatStatus, alive: bool, needs_recovery: bool) -> &'static str {
    if status == SeatStatus::Stopped { "stopped" }
    else if status != SeatStatus::Unknown && alive && !needs_recovery { "running" }
    else { "unknown" }
}

fn activity_status(observed: Option<team_agent_contract::contract::probe::SemanticEvidence>) -> (&'static str, &'static str) {
    use team_agent_contract::contract::probe::SemanticEvidence;
    match observed {
        Some(SemanticEvidence::Busy) => ("working", "normal"),
        Some(SemanticEvidence::Idle) => ("idle", "normal"),
        Some(SemanticEvidence::Fault { .. }) => ("unknown", "error"),
        None => ("unknown", "unknown"),
    }
}


pub fn stop_selected_with_budget(workspace: &Path, state: &Value, budget: std::time::Duration) -> Result<Vec<Value>, BackendError> {
    let deadline = std::time::Instant::now() + budget;
    let team = crate::state::projection::team_state_key(state);
    let mut receipts = Vec::new();
    if let Some(agents) = state.get("agents").and_then(Value::as_object) {
        let agents: Vec<_> = agents.iter().filter(|(_, agent)| is_contract(agent)).collect();
        for (index, &(id, agent)) in agents.iter().enumerate() {
            // Leave time for siblings rather than giving the first seat the entire budget.
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let seat_budget = remaining / u32::try_from(agents.len() - index).unwrap_or(u32::MAX);
            let mut physical = None;
            let result = (|| -> Result<Value, BackendError> {
                let agent_id = crate::model::ids::AgentId::new(id);
                let _ownership = crate::lifecycle::lock::try_acquire_seat_lifecycle_lock(crate::lifecycle::lock::LifecycleLockRequest {
                    workspace, operation: "native-team-stop", team: Some(&team), agent_id: Some(&agent_id),
                }).map_err(|error| std::io::Error::other(error.to_string()))?;
                let seat_id = SeatId::new(id.as_str())?;
                if matches!(backend::authority_check(workspace, &team), Err(BackendError::AuthorityLost { .. })) {
                    let selected = crate::state::selector::resolve_active_team_readonly(
                        workspace, Some(&team), crate::state::selector::SelectorMode::RuntimeOnly,
                    ).map_err(|error| std::io::Error::other(error.to_string()))?;
                    if super::recovery::stop_if_authority_lost(&selected, &seat_id)
                        .map_err(|error| std::io::Error::other(error.to_string()))?
                    {
                        return Ok(json!({"agent_id":id,"status":"stopped","native_authority":"lost","physical_action":"not_attempted"}));
                    }
                }
                let backend = Backend::open_readonly(workspace, &team)?;
                let seat = backend.store.seat(&seat_id)?;
                physical = seat.as_ref().and_then(|seat| seat.physical.clone());
                if (seat.as_ref().is_some_and(|seat| seat.status == SeatStatus::Stopped) && !backend.store.leased(&seat_id)?)
                    || recovery_stopped(&backend, &seat_id, agent)?
                {
                    return Ok(json!({"agent_id":id,"status":"already_stopped"}));
                }
                let receipt = backend::stop_with_budget(workspace, &team, &seat_id, seat_budget)?;
                backend::require_stopped(&receipt)?;
                Ok(json!({"agent_id":id,"status":"stopped","operation":receipt.id,"outcome":receipt.outcome,"stop_receipt":receipt.stop_receipt}))
            })();
            receipts.push(result.unwrap_or_else(|error| json!({
                "agent_id":id,"status":"failed","error":error.to_string(),
                "effect":if matches!(&error, BackendError::StopRefused { .. }) { "NoEffect" } else { "Unknown" },
                "needs_recovery":!matches!(&error, BackendError::StopRefused { .. }),
                "pane_id":physical.as_ref().map(|target| json!(target.pane)).unwrap_or_else(|| agent.get("pane_id").cloned().unwrap_or(Value::Null)),
                "session_name":physical.as_ref().map(|target| &target.session),
                "shared_endpoint":physical.as_ref().map(|target| target.shared_endpoint),
                "endpoint":physical.as_ref().map(|target| json!(target.endpoint)).unwrap_or_else(|| agent.get("tmux_endpoint").cloned().unwrap_or(Value::Null)),
                "process_pid":physical.as_ref().map(|target| target.process.identity.pid),
            })));
        }
    }
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_process_is_not_running_while_startup_needs_recovery() {
        for status in [SeatStatus::Starting, SeatStatus::Ready, SeatStatus::Unknown] {
            assert_eq!(runtime_status(status, true, true), "unknown");
        }
        assert_eq!(runtime_status(SeatStatus::Ready, true, false), "running");
        assert_eq!(runtime_status(SeatStatus::Stopped, true, true), "stopped");
    }

    #[test]
    fn native_activity_requires_independent_semantic_evidence() {
        use team_agent_contract::contract::probe::SemanticEvidence;
        assert_eq!(activity_status(None), ("unknown", "unknown"));
        assert_eq!(activity_status(Some(SemanticEvidence::Idle)), ("idle", "normal"));
        assert_eq!(activity_status(Some(SemanticEvidence::Busy)), ("working", "normal"));
        assert_eq!(activity_status(Some(SemanticEvidence::Fault { code: "native_error".into() })), ("unknown", "error"));
    }

    #[test]
    fn contract_admission_uses_seat_metadata_not_provider_name() {
        let legacy = json!({"provider":"pi","pane_id":"%1","pane_pid":123,"session_id":"legacy"});
        assert!(!is_contract(&legacy));
        for marker in [json!({"runtime_family":"contract"}), json!({"contract_scope":"scope"}), json!({"contract_instance":null})] {
            let mut native = legacy.clone();
            native.as_object_mut().unwrap().extend(marker.as_object().unwrap().clone());
            assert!(is_contract(&native));
        }
        assert!(!is_contract(&json!({"provider":"claude"})));
    }

    #[test]
    fn saved_roster_keeps_recovery_skipped_native_members_out_of_framework_peers() {
        let root = std::env::temp_dir().join(format!("native-member-routing-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let directory = root.join("roles");
        std::fs::create_dir_all(directory.join("agents")).unwrap();
        std::fs::write(directory.join("TEAM.md"), "---\nname: test\n---\nTeam\n").unwrap();
        std::fs::write(directory.join("agents/old.md"), "---\nprovider: pi\n---\nStopped native\n").unwrap();
        std::fs::write(directory.join("agents/new.md"), "---\nprovider: cursor\nmodel: test\n---\nNew native\n").unwrap();
        let state_path = crate::state::persist::runtime_state_path(&root);
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(state_path, serde_json::to_vec(&json!({
            "team_key":"test","active_team_key":"test","team_dir":directory,"session_name":"fixture",
            "agents":{"old":{"provider":"pi_tui","runtime_family":"contract","explicit_stop":true,
                "contract_instance":"lost-instance"}}
        })).unwrap()).unwrap();
        let config = team_config(&root, &directory, "test", Some("new")).unwrap().unwrap();
        let old = config.members.iter().find(|member| member.id == "old").unwrap();
        assert_eq!(old.runtime, config::RuntimeFamily::Contract);
        assert_eq!(old.provider, "pi_tui");
        assert!(!root.join(".team/runtime/contract").exists(), "routing is read-only");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_shutdown_collects_failures_and_continues_to_other_seats() {
        let root = std::env::temp_dir().join(format!("native-stop-selected-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir(&root).unwrap();
        let state = json!({"team_key":"test","agents":{
            "a":{"provider":"cursor","runtime_family":"contract","status":"running","pane_id":"%1","tmux_endpoint":"/tmp/fixture.sock"},
            "b":{"provider":"cursor","runtime_family":"contract","status":"running"}
        }});
        let receipts = stop_selected_with_budget(&root, &state, std::time::Duration::from_secs(20)).unwrap();
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts[0]["status"], "failed");
        assert!(receipts[0]["error"].as_str().is_some_and(|error| !error.is_empty()));
        assert_eq!(receipts[0]["pane_id"], "%1");
        assert_eq!(receipts[1]["status"], "failed");
        std::fs::remove_dir_all(root).unwrap();
    }
}
