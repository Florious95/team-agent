//! Read-only planning; execution remains in the original typed lifecycle ports.
use super::*;
use crate::model::spec::{validate_spec_with_roster, RosterKind};
use crate::model::yaml::{self, Value as Yaml};
use crate::state::selector::{resolve_active_team_readonly, SelectedTeam, SelectorMode};
use crate::transport::Transport;
#[cfg(test)]
use crate::lifecycle::seat_observation::{argv0_names, launched_as_provider, surface_liveness};
#[cfg(all(test, unix))]
use crate::lifecycle::seat_observation::native_observation;
use std::collections::BTreeSet;
#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "unified_start_contract_red.rs"]
mod unified_start_contract_red;

fn checked<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, CliError> {
    result.map_err(|e| refusal(e.to_string()))
}
fn complete(path: &Path) -> bool {
    path.join("TEAM.md").is_file() && path.join("agents").is_dir()
}
fn discover(
    workspace: &Path,
    explicit: Option<&Path>,
    selected: Option<&SelectedTeam>,
) -> Result<PathBuf, CliError> {
    if let Some(path) = explicit {
        return if complete(path) {
            Ok(path.to_owned())
        } else {
            Err(usage(format!("source requires TEAM.md and agents/{START_SOURCE_HELP}")))
        };
    }
    if let Some(selected) = selected {
        return if complete(&selected.team_dir) {
            Ok(selected.team_dir.clone())
        } else {
            Err(refusal(
                "selected role source is incomplete; repair it before start",
            ))
        };
    }
    if complete(workspace) {
        return Ok(workspace.to_owned());
    }
    let dir = workspace.join(".team");
    let mut candidates = BTreeSet::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() && complete(&path) {
                candidates.insert(path.canonicalize()?);
            }
        }
    }
    if candidates.is_empty() {
        return Err(usage(format!(
            "action_required: whole-team start needs --from TEAMDIR containing TEAM.md and agents/*.md. Nothing was written or started.{START_SOURCE_HELP}"
        )));
    }
    if candidates.len() != 1 {
        return Err(usage(format!(
            "action_required: multiple complete team sources {candidates:?}; supply --from TEAMDIR"
        )));
    }
    candidates
        .into_iter()
        .next()
        .ok_or_else(|| usage("missing team source"))
}
fn validate_roster(spec: &Yaml, directory: &Path, roster: RosterKind) -> Result<(), CliError> {
    checked(validate_spec_with_roster(spec, directory, roster))?;
    if let Some(agents) = spec.get("agents").and_then(Yaml::as_list) {
        for agent in agents {
            if let Some(id) = agent.get("id").and_then(Yaml::as_str) {
                logical_agent_id(id)
                    .map_err(|_| refusal("invalid agent identity in selected roster"))?;
            }
        }
    }
    Ok(())
}
fn remember<'a>(plan: &'a mut Plan, path: &Path) -> Result<&'a [u8], CliError> {
    let index = plan.files.iter().position(|(p, _)| p == path).unwrap_or(plan.files.len());
    if index == plan.files.len() {
        plan.files.push((path.to_owned(), std::fs::read(path)?));
    }
    Ok(&plan.files[index].1)
}
fn json_yaml(value: &Yaml) -> Value {
    match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(b) => json!(b),
        Yaml::Int(n) => json!(n),
        Yaml::Float(n) => json!(n),
        Yaml::Str(s) => json!(s),
        Yaml::List(values) => Value::Array(values.iter().map(json_yaml).collect()),
        Yaml::Map(values) => Value::Object(
            values
                .iter()
                .map(|(k, v)| (k.clone(), json_yaml(v)))
                .collect(),
        ),
    }
}
fn role(
    plan: &mut Plan,
    selected: &SelectedTeam,
    id: &str,
    source: Option<&Path>,
) -> Result<(PathBuf, Value), CliError> {
    let path = match source {
        Some(path) => path.to_owned(),
        None => checked(crate::lifecycle::launch::role_source::resolve_role_source(
            &selected.run_workspace,
            &selected.team_dir,
            &selected.state,
            &AgentId::new(id),
        ))?,
    };
    let team_path = selected.team_dir.join("TEAM.md");
    remember(plan, &team_path)?;
    remember(plan, &path)?;
    let (team, _) = checked(crate::compiler::read_front_matter(&team_path))?;
    let compiled = checked(crate::compiler::compile_role_agent(
        &path,
        &team,
        &selected.run_workspace.to_string_lossy(),
    ))?;
    if compiled.id != id {
        return Err(refusal(format!("role identity mismatch for {id}")));
    }
    Ok((path, json_yaml(&compiled.agent)))
}
fn provider(row: &Value) -> &str {
    row.get("provider").and_then(Value::as_str).unwrap_or("pi")
}
fn topology(state: &Value) -> Value {
    let mut owner = serde_json::Map::new();
    for key in ["pane_id", "provider", "owner_epoch", "machine_fingerprint", "leader_session_uuid", "tmux_socket", "session_name"] {
        owner.insert(
            key.into(),
            state
                .get("team_owner")
                .and_then(|o| o.get(key))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    json!({"tmux_socket": state.get("tmux_socket"), "transport": state.get("transport"), "owner": owner, "owner_epoch": state.get("owner_epoch")})
}
fn has_native_incarnation(row: &Value) -> bool {
    use crate::contract_runtime::seat_binding::SeatBinding;
    SeatBinding::decode(row) == SeatBinding::ContractRecorded
}
fn relevant(row: &Value) -> Value {
    let mut object = serde_json::Map::new();
    let native_identity = has_native_incarnation(row);
    for key in [
        "provider",
        "cli_args",
        "pi_rpc",
        "status",
        "explicit_stop",
        "pane_id",
        "pane_pid",
        "pane_birth_identity",
        "window",
        "session_id",
        "contract_instance",
        "generation",
        "dynamic_role_file",
        "owner_team_id",
        "spawn_epoch",
        "spawned_at",
    ] {
        // Native incarnation is authoritative even after its carrier dies. Keep
        // intent/config fences; the mutator separately validates native sessions
        // and physical receipts. Legacy seats still need carrier observations.
        if native_identity && matches!(key, "status" | "pane_id" | "pane_pid" | "pane_birth_identity" | "window" | "session_id" | "spawned_at") {
            continue;
        }
        object.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
    }
    Value::Object(object)
}
fn same_provider(left: &str, right: &str) -> bool {
    match (
        crate::provider::wire::parse_provider(left),
        crate::provider::wire::parse_provider(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => crate::contract_runtime::registry::same_provider(left, right),
    }
}
fn drift(row: &Value, compiled: &Value) -> bool {
    !same_provider(provider(row), provider(compiled))
        || row["cli_args"] != compiled["cli_args"]
        || row
            .get("as_launched_dangerously_skip_permissions")
            .and_then(Value::as_bool)
            .zip(
                compiled
                    .get("dangerously_skip_permissions")
                    .and_then(Value::as_bool),
            )
            .is_some_and(|(old, new)| old != new)
        || row
            .get("model")
            .filter(|v| !v.is_null())
            .zip(compiled.get("model").filter(|v| !v.is_null()))
            .is_some_and(|(old, new)| old != new)
}
#[cfg(unix)]
fn native_settings_changed(
    old: &crate::contract_runtime::config::RoleConfig,
    current: &crate::contract_runtime::config::RoleConfig,
) -> bool {
    old.provider != current.provider
        || old.model != current.model
        || old.effort != current.effort
        || old.bypass != current.bypass
        || old.cli_args != current.cli_args
}

fn check_native_noop_settings(
    selected: &SelectedTeam,
    id: &str,
    row: &Value,
) -> Result<(), CliError> {
    #[cfg(unix)]
    if crate::contract_runtime::framework::is_contract(row) {
        use team_agent_contract::contract::types::SeatId;
        let backend = checked(crate::contract_runtime::backend::Backend::open_readonly(
            &selected.run_workspace,
            &selected.team_key,
        ))?;
        let seat = checked(backend.store.seat(&checked(SeatId::new(id))?))?
            .ok_or_else(|| refusal("missing native snapshot identity"))?;
        if row.get("contract_instance").and_then(Value::as_str)
            != Some(seat.identity.instance.as_str())
            || row.get("generation").and_then(Value::as_u64) != Some(seat.identity.generation.0)
        {
            return Err(refusal("native incarnation changed during no-op planning"));
        }
        let old = checked(crate::contract_runtime::backend::read_role(
            &backend.binding,
            &seat.identity,
        ))?;
        let config = checked(crate::contract_runtime::framework::team_config(
            &selected.run_workspace,
            &selected.team_dir,
            &selected.team_key,
            Some(id),
        ))?
        .ok_or_else(|| refusal("missing native configuration"))?;
        let current = config
            .roles
            .iter()
            .find(|role| role.id.as_str() == id)
            .ok_or_else(|| refusal("native role no longer configured"))?;
        if native_settings_changed(&old, current) {
            return Err(refusal(format!(
                "native launch configuration drift for {id}; stop before applying settings"
            )));
        }
        checked(crate::contract_runtime::backend::preflight_start_role(
            &selected.run_workspace,
            &selected.team_key,
            current,
        ))?;
    }
    Ok(())
}

/// Shared positive observation, with only the CLI error envelope adapted.
fn observe(selected: &SelectedTeam, id: &str, row: &Value) -> Result<Observation, CliError> {
    checked(crate::lifecycle::seat_observation::observe(selected, id, row))
}
fn start_args(plan: &Plan, id: &str, patch: RoleConfigPatch) -> StartAgentArgs {
    StartAgentArgs {
        agent: id.into(),
        workspace: plan.scope.workspace.clone(),
        team: plan.scope.team.clone(),
        role_config: patch,
        force: false,
        allow_fresh: plan.intent.session == SessionPolicy::Auto,
        json: true,
    }
}
fn stop_args(plan: &Plan, id: &str) -> StopAgentArgs {
    StopAgentArgs {
        agent: id.into(),
        workspace: plan.scope.workspace.clone(),
        team: plan.scope.team.clone(),
        json: true,
    }
}
fn check_incarnation_cwd(selected: &SelectedTeam, row: &Value) -> Result<(), CliError> {
    if let Some(cwd) = row
        .get("spawn_cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
    {
        let cwd = checked(Path::new(cwd).canonicalize())?;
        if !cwd.is_dir() || !cwd.starts_with(&selected.run_workspace) {
            return Err(refusal("legacy incarnation cwd is outside the selected workspace; no context or scope fallback"));
        }
    }
    Ok(())
}
fn admit_seat_preflight(plan: &mut Plan, id: &str, team: bool, result: Result<(), CliError>) -> Result<bool, CliError> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if team && plan.intent.verb == Verb::Start => {
            plan.skipped.push(json!({"agent":id,"reason":"preflight_blocked",
                "error":crate::redaction::redact_external_text(&error.to_string())}));
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn preflight_start(selected: &SelectedTeam, id: &str, row: &Value, session_policy: SessionPolicy) -> Result<(), CliError> {
    preflight_transition(selected, id, row, session_policy, false)
}

fn preflight_transition(
    selected: &SelectedTeam,
    id: &str,
    row: &Value,
    session_policy: SessionPolicy,
    before_stop: bool,
) -> Result<(), CliError> {
    #[cfg(unix)]
    if crate::contract_runtime::framework::is_contract(row) {
        let config = checked(crate::contract_runtime::framework::team_config(
            &selected.run_workspace,
            &selected.team_dir,
            &selected.team_key,
            Some(id),
        ))?
        .ok_or_else(|| refusal("missing native role config"))?;
        let role = config
            .roles
            .iter()
            .find(|r| r.id.as_str() == id)
            .ok_or_else(|| refusal("missing native role"))?;
        checked(crate::native_args::contract(role.provider.as_str(), id, &selected.run_workspace, &role.cli_args))?;
        if checked(crate::contract_runtime::backend::preflight_role(
            &selected.run_workspace,
            &selected.team_key,
            role,
            before_stop,
        ))? {
            checked(crate::contract_runtime::backend::preflight(&config))?;
        }
        return Ok(());
    }
    let provider = crate::provider::wire::parse_provider(provider(row))
        .ok_or_else(|| refusal("unknown provider before restart"))?;
    for field in ["session_id", "rollout_path", "last_result_at", "spawn_cwd"] {
        if row
            .get(field)
            .is_some_and(|value| !value.is_null() && !value.is_string())
        {
            return Err(refusal(format!("invalid resume metadata: {field}")));
        }
    }
    if crate::lifecycle::restart::classify_first_send_at(
        row.get("first_send_at").unwrap_or(&Value::Null),
    ) == crate::lifecycle::FirstSendAtState::Corrupt
    {
        return Err(refusal("invalid first_send_at metadata before stop"));
    }
    let session = row
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(crate::provider::SessionId::new);
    if session_policy == SessionPolicy::Preserve
        && !crate::lifecycle::restart::restart_agent_never_captured(
            row,
            session.as_ref().map(|sid| sid.as_str()),
        )
        && session.is_none()
    {
        return Err(refusal(format!(
            "resume_not_ready before stop: {id} has no captured session for its existing task context; restore its session, or with approval run `team-agent agent reset {} --discard-session --workspace {} --team {}`",
            shell_quote(id), shell_quote(&selected.run_workspace.to_string_lossy()), shell_quote(&selected.team_key)
        )));
    }
    let rollout = row
        .get("rollout_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(crate::provider::RolloutPath::new);
    if session.is_some()
        && row
            .get("spawn_cwd")
            .and_then(Value::as_str)
            .is_none_or(|cwd| cwd.is_empty())
    {
        return Err(refusal("resume metadata lacks the scoped spawn cwd"));
    }
    check_incarnation_cwd(selected, row)?;
    if row
        .get("task_prompt_delivered")
        .is_some_and(|value| !value.is_null() && !value.is_boolean())
    {
        return Err(refusal("invalid task context metadata before stop"));
    }
    let (exists, checked_paths) = session
        .as_ref()
        .map(|session| {
            crate::lifecycle::restart::surface_resume_backing_probe(
                &selected.run_workspace,
                &AgentId::new(id),
                row,
                provider,
                session,
                rollout.as_ref(),
            )
        })
        .unwrap_or_default();
    let mode = crate::lifecycle::restart::decide_start_mode(
        crate::provider::wire::provider_wire(provider),
        session.as_ref(),
        rollout.as_ref(),
        exists,
        session_policy == SessionPolicy::Auto,
    );
    if mode == crate::lifecycle::StartMode::Noop {
        return Err(refusal(format!("resume_not_ready before stop: {id}; backing_checked={checked_paths:?}; choose --session auto only if fresh fallback is acceptable")));
    }
    Ok(())
}
fn start_new(
    plan: &mut Plan,
    selected: &SelectedTeam,
    id: &str,
    source: Option<PathBuf>,
) -> Result<(), CliError> {
    let request = crate::lifecycle::seat_start::StartRequest {
        workspace: plan.scope.workspace.clone(), team: plan.scope.team.clone(),
        agent: AgentId::new(id), role_file: source,
        patch: plan.intent.patch.clone(), session: plan.intent.session,
    };
    let declaration = checked(crate::lifecycle::seat_start::resolve(&request, Some(selected)))?;
    checked(crate::lifecycle::seat_start::preflight(&request, Some(selected), &declaration))?;
    let team_source = selected.team_dir.join("TEAM.md");
    if team_source.is_file() { remember(plan, &team_source)?; }
    if let Some(source) = &declaration.source { remember(plan, source)?; }
    let description = checked(crate::lifecycle::seat_start::describe_resolved(
        &request, Some(selected), false, &declaration,
    ))?;
    plan.steps.push(Step::UnifiedStart { request, description });
    Ok(())
}

/// Check only a possible team creation, before any claim or migration.
pub(super) fn roster_refusal(intent: &Intent, args: &[String]) -> Result<Option<Value>, CliError> {
    let Subject::Team { source } = &intent.subject else { return Ok(None) };
    if intent.verb != Verb::Start { return Ok(None) }
    let workspace = if intent.pinned_workspace { intent.workspace.clone() } else {
        checked(crate::model::paths::canonical_run_workspace(&intent.workspace))?
    };
    if !crate::state::persist::runtime_state_path(&workspace).is_file() { return Ok(None) }
    let raw = crate::state::persist::load_runtime_state_without_migrations(&workspace)?;
    let selected = resolve_active_team_readonly(&workspace, intent.team.as_deref(), SelectorMode::RuntimeOnly).ok();
    let team = selected.as_ref().map(|s| s.team_key.as_str()).or(intent.team.as_deref()).unwrap_or("current");
    if crate::lifecycle::launch::surface_has_runtime_team(&raw, team) { return Ok(None) }
    let source = discover(&workspace, source.as_deref(), None)?;
    // A conflicting terminal belongs to the regular start preflight, not
    // a recommendation to restart a sibling on the basis of a derived UUID.
    let Ok(starter) = crate::state::caller::from_state(&raw) else { return Ok(None); };
    let siblings = crate::state::roster_siblings::captured_siblings_with_starter(&workspace, &raw, team, &source, Some(&starter));
    if siblings.is_empty() { return Ok(None) }
    // The planner must validate the roster and actually select team creation.
    if !plan(intent.clone())?.steps.iter().any(|step| matches!(step, Step::CreateTeam(_))) {
        return Ok(None);
    }
    let mut actions: Vec<_> = siblings.iter().filter(|s| s["owner"] != "another_live_leader")
        .filter_map(|s| s["team"].as_str()).map(|key| format!("team-agent restart --team {}", shell_quote(key))).collect();
    let mut command = String::from("team-agent start");
    for arg in args { command.push(' '); command.push_str(&shell_quote(arg)); }
    command.push_str(" --fresh-roster");
    actions.push(command);
    Ok(Some(json!({"ok":false,"reason":"roster_shared_with_captured_sibling","current_state":"unchanged",
        "siblings":siblings,"next_actions":actions})))
}

pub(super) fn plan(intent: Intent) -> Result<Plan, CliError> {
    plan_with_observer(intent, observe)
}
fn no_eligible(mut plan: Plan, reason: &'static str) -> Plan {
    plan.steps.clear();
    plan.no_eligible = Some(reason);
    plan
}

fn plan_with_observer(
    intent: Intent,
    observe: impl Fn(&SelectedTeam, &str, &Value) -> Result<Observation, CliError>,
) -> Result<Plan, CliError> {
    let mut plan = Plan {
        scope: ResolvedScope {
            workspace: intent.workspace.clone(),
            team: intent.team.clone(),
        },
        intent,
        steps: vec![],
        skipped: vec![],
        no_eligible: None,
        files: vec![],
        expected: BTreeMap::new(),
        topology: None,
    };
    let runtime_workspace = if plan.intent.pinned_workspace {
        plan.scope.workspace.clone()
    } else {
        checked(crate::model::paths::canonical_run_workspace(
            &plan.scope.workspace,
        ))?
    };
    let has_state = crate::state::persist::runtime_state_path(&runtime_workspace).is_file();
    if has_state {
        plan.scope.workspace = runtime_workspace;
    }
    if !has_state {
        let runtime = plan.scope.workspace.join(".team/runtime");
        let mut spec_only = plan.scope.workspace.join("team.spec.yaml").is_file();
        if runtime.is_dir() {
            for entry in std::fs::read_dir(runtime)? {
                spec_only |= entry?.path().join("team.spec.yaml").is_file();
            }
        }
        if spec_only {
            return Err(refusal("runtime spec exists without its state; select the owning workspace or repair it explicitly"));
        }
    }
    let raw = if has_state {
        Some(crate::state::persist::load_runtime_state_without_migrations(&plan.scope.workspace)?)
    } else {
        None
    };
    if raw.as_ref().is_some_and(|state| {
        !state.is_object() || state.get("teams").is_some_and(|teams| !teams.is_object())
    }) {
        return Err(refusal(
            "invalid runtime state; creation is not a repair fallback",
        ));
    }
    let new_named_team =
        raw.as_ref()
            .zip(plan.intent.team.as_deref())
            .is_some_and(|(raw, team)| {
                !(team == "current"
                    || crate::lifecycle::launch::surface_has_runtime_team(raw, team)
                    || crate::state::projection::team_state_key(raw) == team
                        && crate::lifecycle::launch::surface_is_leader_bootstrap(raw)
                    || raw.get("teams")
                        .and_then(|t| t.get(team))
                        .is_some_and(crate::lifecycle::launch::surface_is_leader_bootstrap))
            });
    let selected = if has_state && !new_named_team {
        Some(resolve_active_team_readonly(
            &plan.scope.workspace,
            plan.intent.team.as_deref(),
            SelectorMode::RuntimeOnly,
        )?)
    } else {
        None
    };
    let initialized = selected
        .as_ref()
        .is_some_and(|s| crate::lifecycle::launch::surface_has_runtime_team(&s.state, &s.team_key));
    if plan.intent.verb == Verb::Start {
        if let Subject::Agent(id) = &plan.intent.subject {
            let id = id.clone();
            if let Some(selected) = &selected {
                plan.scope.workspace = selected.run_workspace.clone();
                plan.scope.team = Some(selected.team_key.clone());
            } else if plan.scope.team.is_none() {
                plan.scope.team = Some("current".into());
            }
            let request = plan.intent.seat_request(&plan.scope.workspace, plan.scope.team.as_deref(), &id);
            let declaration = checked(crate::lifecycle::seat_start::resolve(&request, selected.as_ref()))?;
            checked(crate::lifecycle::seat_start::preflight(&request, selected.as_ref(), &declaration))?;
            if let Some(source) = &declaration.source { remember(&mut plan, source)?; }
            if let Some(selected) = &selected {
                plan.topology = Some(topology(&selected.state));
                let team_source = selected.team_dir.join("TEAM.md");
                if team_source.is_file() { remember(&mut plan, &team_source)?; }
                if initialized {
                    let existing_spec = selected.spec_path.as_ref().filter(|path| path.is_file());
                    let spec = if let Some(path) = existing_spec {
                        remember(&mut plan, path)?;
                        checked(yaml::loads(&std::fs::read_to_string(path)?))?
                    } else {
                        checked(crate::lifecycle::restart::compile_runtime_spec_from_roles(
                            &selected.run_workspace, &selected.team_key, &selected.state,
                        ))?
                    };
                    validate_roster(&spec, &selected.run_workspace, RosterKind::Persisted)?;
                    if existing_spec.is_none() {
                        plan.steps.push(Step::RestoreSpec { workspace: selected.run_workspace.clone(), team: selected.team_key.clone(), compiled: spec });
                    }
                }
            }
            let live = if let Some((selected, row)) = selected.as_ref().and_then(|selected| selected.state["agents"].get(id.as_str()).map(|row|(selected,row))) {
                match observe(selected, id.as_str(), row)? {
                    Observation::Live => true,
                    Observation::StoppedVerified | Observation::ProviderExited | Observation::Unstarted => false,
                    observation @ (Observation::NativeReconcile | Observation::Unknown) => return Err(refusal(crate::lifecycle::seat_start::unverified_start_guidance(&request, row, observation))),
                }
            } else { false };
            if let Some(row) = selected.as_ref().and_then(|selected| selected.state["agents"].get(id.as_str())) {
                let mut expected = relevant(row);
                #[cfg(unix)]
                if live && !has_native_incarnation(row) {
                    if let Some(pid) = crate::lifecycle::carrier::pane_pid(row) {
                        expected["_birth"] = json!(checked(team_agent_contract::host::process::process_birth_identity(pid))?);
                    }
                }
                plan.expected.insert(id.as_str().into(), expected);
            }
            let description = checked(crate::lifecycle::seat_start::describe_resolved(&request, selected.as_ref(), live, &declaration))?;
            let repair = description.op == "already_running" && selected.as_ref().is_some_and(|s|
                s.state["agents"][id.as_str()]["status"] != "running" || !s.state["agents"][id.as_str()]["pane_id"].is_string()
                    && !has_native_incarnation(&s.state["agents"][id.as_str()]));
            if description.op == "already_running" && !repair {
                plan.skipped.push(json!({"agent":id.as_str(),"reason":"already_running",
                    "declaration":description.declaration,"defaulted":description.defaulted}));
            } else {
                plan.steps.push(Step::UnifiedStart { request, description });
            }
            return Ok(plan);
        }
    }
    if !initialized {
        if plan.intent.verb != Verb::Start || !matches!(plan.intent.subject, Subject::Team { .. }) {
            return Err(refusal("no initialized team; use start --from TEAMDIR"));
        }
        let explicit = match &plan.intent.subject {
            Subject::Team { source } => source.as_deref(),
            _ => None,
        };
        if new_named_team && explicit.is_none() {
            return Err(usage(format!(
                "new whole-team --team start requires explicit --from; existing runtime is not a creation source.{START_SOURCE_HELP}"
            )));
        }
        let source = discover(&plan.scope.workspace, explicit, None)?;
        let compiled = checked(crate::compiler::compile_team(&source))?;
        validate_roster(&compiled, &source, RosterKind::Runnable)?;
        let create = QuickStartArgs {
            workspace: plan.scope.workspace.clone(),
            agents_dir: source.clone(),
            name: None,
            team_id: plan.intent.team.clone(),
            yes: false,
            json: true,
            detail: true,
            backend: None,
        };
        #[cfg(unix)]
        if let Some(config) = checked(crate::contract_runtime::config::read_team(&create))? {
            for role in config.roles {
                checked(crate::native_args::contract(role.provider.as_str(), role.id.as_str(), &config.workspace.path, &role.cli_args))?;
            }
        }
        remember(&mut plan, &source.join("TEAM.md"))?;
        for entry in std::fs::read_dir(source.join("agents"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "md") {
                remember(&mut plan, &path)?;
            }
        }
        plan.steps.push(Step::CreateTeam(create));
        return Ok(plan);
    }
    let selected = selected.ok_or_else(|| refusal("missing selected runtime"))?;
    plan.scope = ResolvedScope {
        workspace: selected.run_workspace.clone(),
        team: Some(selected.team_key.clone()),
    };
    plan.topology = Some(topology(&selected.state));
    if let Subject::Team {
        source: Some(source),
    } = &plan.intent.subject
    {
        if source.canonicalize()? != selected.team_dir.canonicalize()? {
            return Err(refusal("source differs from selected team's role source"));
        }
    }
    let target = match &plan.intent.subject {
        Subject::Agent(id) => Some(id.clone()),
        _ => None,
    };
    let owner_gate = if plan.intent.verb == Verb::Stop && target.is_none() {
        crate::lifecycle::launch::ensure_stop_owner_allowed_for_state
    } else { crate::lifecycle::launch::ensure_owner_allowed_for_state };
    checked(owner_gate(&selected.state, target.as_ref()))?;
    if plan.intent.verb == Verb::Stop && target.is_none() {
        plan.steps.push(Step::Shutdown(ShutdownArgs {
            workspace: plan.scope.workspace.clone(),
            team: plan.scope.team.clone(),
            keep_logs: true,
            json: true,
        }));
        return Ok(plan);
    }
    #[cfg(unix)]
    if plan.intent.verb == Verb::Stop {
        if let Some((id, row)) = target.as_ref().and_then(|id| selected.state["agents"].get(id.as_str()).map(|row| (id, row))) {
            if crate::contract_runtime::framework::is_contract(row)
                && crate::contract_runtime::recovery::preflight_stop_without_authority(&selected, id.as_str())?
            {
                // This is only a plan. Locked execution re-proves absence and
                // publishes metadata; it never synthesizes a native receipt.
                plan.expected.insert(id.as_str().into(), relevant(row));
                plan.steps.push(Step::StopAgent(stop_args(&plan, id.as_str())));
                return Ok(plan);
            }
        }
    }
    let spec = selected.spec_path.as_ref().filter(|p| p.is_file());
    let missing_spec = spec.is_none();
    if missing_spec && plan.intent.verb == Verb::Restart && target.is_none() {
        // Keep restart's stopped-roster fence ahead of spec/source admission.
        // Its original locked handler owns reconstruction for active rosters.
        let rows = selected
            .state
            .get("agents")
            .and_then(Value::as_object)
            .ok_or_else(|| refusal("missing agents"))?;
        let mut active = false;
        for (id, row) in rows {
            if !crate::state::projection::agent_explicit_stop(row)
                && !crate::state::projection::agent_stopped_for_restart(row)
            {
                if observe(&selected, id, row)? == Observation::Unknown {
                    return Err(refusal("unknown physical identity"));
                }
                active = true;
            } else {
                plan.skipped.push(json!({"agent":id,"reason":if crate::state::projection::agent_explicit_stop(row){"explicit_stop"}else{"stopped_preserved_by_original_restart"},"observation":Observation::Unstarted}));
            }
        }
        if !active {
            return Ok(no_eligible(
                plan,
                "stopped roster requires explicit team start",
            ));
        }
        // Validate the same static and dynamic roles as locked reconstruction,
        // without restoring a missing spec or changing the stopped-roster fence.
        checked(crate::lifecycle::restart::compile_runtime_spec_from_roles(
            &selected.run_workspace, &selected.team_key, &selected.state,
        ))?;
        plan.steps.push(Step::RestartTeam(restart_args(&plan)));
        return Ok(plan);
    }
    let runtime_spec =
        crate::model::paths::runtime_spec_path(&selected.run_workspace, &selected.team_key);
    let spec_value = match spec {
        Some(path) => checked(yaml::loads(&std::fs::read_to_string(path)?))?,
        None if plan.intent.verb != Verb::Stop => checked(
            crate::lifecycle::restart::compile_runtime_spec_from_roles(
                &selected.run_workspace, &selected.team_key, &selected.state,
            ),
        )?,
        None => return Err(refusal("runtime spec missing; team stop can inspect and stop the selected runtime without rebuilding it")),
    };
    validate_roster(
        &spec_value,
        spec.unwrap_or(&runtime_spec)
            .parent()
            .unwrap_or(&selected.run_workspace),
        if plan.intent.verb == Verb::Start { RosterKind::Persisted } else { RosterKind::Runnable },
    )?;
    let spec_ids: BTreeSet<String> = spec_value
        .get("agents")
        .and_then(Yaml::as_list)
        .ok_or_else(|| refusal("invalid runtime roster"))?
        .iter()
        .map(|a| {
            a.get("id")
                .and_then(Yaml::as_str)
                .map(str::to_string)
                .ok_or_else(|| refusal("invalid runtime role ID"))
        })
        .collect::<Result<_, _>>()?;
    let rows = selected
        .state
        .get("agents")
        .and_then(Value::as_object)
        .ok_or_else(|| refusal("missing runtime agents"))?;
    let ids = if let Some(id) = target.as_ref() {
        vec![id.as_str().to_owned()]
    } else {
        let source = discover(&plan.scope.workspace, None, Some(&selected))?;
        let compiled = checked(crate::compiler::compile_team(&source))?;
        validate_roster(&compiled, &source, RosterKind::Runnable)?;
        let mut ids: BTreeSet<String> = rows.keys().cloned().collect();
        if let Some(agents) = compiled.get("agents").and_then(Yaml::as_list) {
            for agent in agents {
                if let Some(id) = agent.get("id").and_then(Yaml::as_str) {
                    ids.insert(id.into());
                }
            }
        }
        for id in &spec_ids {
            if !rows.contains_key(id) {
                // With no row, only a compiled role can put this ID in the roster.
                if !ids.contains(id) {
                    plan.skipped.push(json!({"agent":id,"reason":"spec_only"}));
                    continue;
                }
                let scope = format!(
                    "--workspace {} --team {}",
                    shell_quote(&selected.run_workspace.to_string_lossy()),
                    shell_quote(&selected.team_key),
                );
                return Err(refusal(format!(
                    "SpecOnly {id}: state/spec mismatch; rejoin with `team-agent start {id} {scope}` \
                     or remove with `team-agent agent remove {id} --from-spec --confirm {scope}`"
                )));
            }
        }
        ids.into_iter().collect()
    };
    let team = target.is_none();
    let mut observations = Vec::new();
    for id in ids {
        let row = rows.get(&id);
        if row.is_some() != spec_ids.contains(&id) {
            return Err(refusal(format!("state/spec mismatch for {id}")));
        }
        let Some(row) = row else {
            if team
                && selected
                    .state
                    .pointer(&format!("/agent_lifecycle/{id}/state"))
                    .and_then(Value::as_str)
                    == Some("retired")
            {
                plan.skipped.push(json!({"agent":id,"reason":"retired"}));
                continue;
            }
            if plan.intent.verb != Verb::Start {
                return Err(refusal("restart/stop never implicitly add agents"));
            }
            let source = plan.intent.role_file.clone().or_else(|| {
                let p = selected.team_dir.join("agents").join(format!("{id}.md"));
                p.is_file().then_some(p)
            });
            let admission = checked(crate::contract_runtime::framework::team_config(
                &selected.run_workspace, &selected.team_dir, &selected.team_key, Some(&id))).map(|_| ());
            if !admit_seat_preflight(&mut plan, &id, team, admission)? {
                continue;
            }
            start_new(&mut plan, &selected, &id, source)?;
            continue;
        };
        if let Some(source) = plan.intent.role_file.as_ref() {
            let expected = checked(crate::lifecycle::launch::role_source::resolve_role_source(
                &selected.run_workspace,
                &selected.team_dir,
                &selected.state,
                &AgentId::new(&id),
            ))?;
            if source.canonicalize()? != expected.canonicalize()? {
                return Err(refusal("registered agent cannot replace its role source"));
            }
        }
        let explicit = crate::state::projection::agent_explicit_stop(row);
        let preserve_stop = team && explicit && matches!(plan.intent.verb, Verb::Start | Verb::Restart);
        let obs = if preserve_stop {
            Observation::Unstarted
        } else {
            observe(&selected, &id, row)?
        };
        let actions = seat_actions(
            plan.intent.verb,
            obs,
            explicit,
            plan.intent.patch != RoleConfigPatch::default() || plan.intent.role_file.is_some(),
            team,
        )?;
        if actions.is_empty() {
            if obs == Observation::Live && plan.intent.verb == Verb::Start {
                let (_, compiled) = role(&mut plan, &selected, &id, None)?;
                let admission = check_native_noop_settings(&selected, &id, row);
                if !admit_seat_preflight(&mut plan, &id, team, admission)? {
                    continue;
                }
                if drift(row, &compiled) {
                    return Err(refusal(format!(
                        "known launch configuration drift for running {id}; stop before applying"
                    )));
                }
            }
            plan.skipped.push(json!({"agent":id,"reason":if preserve_stop{"explicit_stop"}else if obs==Observation::Live{"already_running"}else{"already_stopped"},"observation":obs}));
        } else {
            if plan.intent.verb != Verb::Stop {
                let (_, compiled) = role(&mut plan, &selected, &id, None)?;
                if !same_provider(provider(row), provider(&compiled)) {
                    return Err(refusal("registered provider cannot change"));
                }
                let admission = if actions.first() == Some(&"stop") {
                    preflight_transition(&selected, &id, row, plan.intent.session, true)
                } else { preflight_start(&selected, &id, row, plan.intent.session) };
                if !admit_seat_preflight(&mut plan, &id, team, admission)? {
                    continue;
                }
            }
            for action in actions {
                match action {
                    "stop" => plan.steps.push(Step::StopAgent(stop_args(&plan, &id))),
                    _ => plan.steps.push(Step::StartAgent(start_args(
                        &plan,
                        &id,
                        plan.intent.patch.clone(),
                    ))),
                }
            }
        }
        let mut expected = relevant(row);
        #[cfg(unix)]
        if obs == Observation::Live && !has_native_incarnation(row) {
            if let Some(pid) = crate::lifecycle::carrier::pane_pid(row) {
                expected["_birth"] = json!(checked(
                    team_agent_contract::host::process::process_birth_identity(pid)
                )?);
            }
        }
        plan.expected.insert(id.clone(), expected);
        observations.push((id, obs, explicit));
    }
    if team && plan.intent.verb == Verb::Restart {
        let eligible: Vec<_> = observations
            .iter()
            .filter(|(_, _, explicit)| !explicit)
            .collect();
        if eligible.is_empty() {
            return Ok(no_eligible(
                plan,
                "use team start to explicitly activate the roster",
            ));
        }
        let shutdown = selected.state.get("status").and_then(Value::as_str) == Some("shutdown");
        if !shutdown
            && !eligible.iter().any(|(id, _, _)| {
                rows.get(id.as_str())
                    .is_some_and(|row| !crate::state::projection::agent_stopped_for_restart(row))
            })
        {
            plan.skipped.extend(eligible.iter().map(|(id,obs,_)| json!({"agent":id,"observation":obs,"reason":"stopped_preserved_by_original_restart"})));
            return Ok(no_eligible(
                plan,
                "stopped roster requires explicit team start",
            ));
        }
        if !shutdown
            || eligible
                .iter()
                .any(|(_, obs, _)| *obs == Observation::Live)
        {
            for (id, obs, _) in &eligible {
                if rows
                    .get(id.as_str())
                    .is_some_and(crate::state::projection::agent_stopped_for_restart)
                {
                    plan.skipped.push(json!({"agent":id,"observation":obs,"reason":"stopped_preserved_by_original_restart"}));
                }
            }
            plan.steps.clear();
            plan.steps.push(Step::RestartTeam(restart_args(&plan)));
        }
    }
    if team
        && plan.steps.is_empty()
        && !plan
            .skipped
            .iter()
            .any(|s| s.get("reason").and_then(Value::as_str) == Some("already_running"))
    {
        return Ok(no_eligible(plan, "no eligible roster"));
    }
    if missing_spec {
        plan.steps.insert(
            0,
            Step::RestoreSpec {
                workspace: selected.run_workspace,
                team: selected.team_key,
                compiled: spec_value,
            },
        );
    }
    Ok(plan)
}
// A roster step represents multiple seats. Read the same bytes frozen by the
// planner, not a fresh copy of a role that may already have changed.
pub(super) fn preview_args(plan: &Plan, step: &Step, result: &mut Value) {
    if !matches!(step, Step::CreateTeam(_) | Step::RestartTeam(_) | Step::StartAgent(_)) { return; }
    for (path, bytes) in &plan.files {
        if path.extension().is_none_or(|ext| ext != "md") || path.ends_with("TEAM.md") { continue; }
        let Ok(text) = std::str::from_utf8(bytes) else { continue };
        let (meta, _) = crate::compiler::split_front_matter(text);
        let Some(args) = meta.get("cli_args").filter(|v| v.as_list().is_some_and(|a| !a.is_empty())) else { continue };
        let Some(id) = meta.get("agent_id").or_else(|| meta.get("name")).and_then(Yaml::as_str)
            .or_else(|| path.file_stem().and_then(|stem| stem.to_str())) else { continue };
        match step.agent() {
            Some(agent) if agent == id => result["declaration"]["cli_args"] = json_yaml(args),
            None => result["cli_args"][id] = json_yaml(args),
            _ => (),
        }
    }
}

pub(super) fn route_receipt(step: &Step, result: &mut Value) {
    let ignored = crate::native_args::ignored();
    match step {
        Step::UnifiedStart { .. } | Step::StartAgent(_) => {
            if let Some(flags) = step.agent().and_then(|seat| ignored.get(seat)) {
                result["route_ignored"] = json!(flags);
            }
        }
        Step::CreateTeam(_) | Step::RestartTeam(_) if !ignored.is_empty() => {
            result["route_ignored"] = json!(ignored);
        }
        _ => (),
    }
}

fn restart_args(plan: &Plan) -> RestartArgs {
    RestartArgs {
        workspace: plan.scope.workspace.clone(),
        team: plan.scope.team.clone(),
        allow_fresh: plan.intent.session == SessionPolicy::Auto,
        session_converge_deadline_ms: plan.intent.session_converge_deadline_ms,
        json: true,
        detail: true,
    }
}

// Accept only topology changes attributable to this completed startup and its
// own leader claim. Concurrent owners, incarnations and endpoints still refuse.
#[cfg(unix)]
fn claim_matches_topology(scope: &ResolvedScope, next: &Value, receipt: &Value) -> bool {
    let Some(claim) = receipt.get("leader_claim_receipt") else { return false; };
    if claim.get("workspace") != Some(&json!(scope.workspace))
        || claim.get("team") != Some(&json!(scope.team))
        || !claim["owner"].is_object() || !claim["receiver"].is_object()
        || claim["owner_epoch"].as_u64().is_none()
        || claim["owner"]["pane_id"] != claim["receiver"]["pane_id"]
    { return false; }
    let mut expected = topology(&json!({"team_owner": claim["owner"], "owner_epoch": claim["owner_epoch"]}));
    // These optional raw owner fields are not part of the typed TeamOwner;
    // when present they must agree with this claim's physical receiver.
    for key in ["tmux_socket", "session_name"] {
        let current = &next["owner"][key];
        if !current.is_null() {
            let agrees = if key == "tmux_socket" {
                current.as_str().zip(claim["receiver"][key].as_str())
                    .is_some_and(|(a, b)| crate::topology::same_endpoint(a, b))
            } else { current == &claim["receiver"][key] };
            if !agrees { return false; }
        }
        expected["owner"][key] = current.clone();
    }
    expected["owner"] == next["owner"] && expected["owner_epoch"] == next["owner_epoch"]
}
// Legacy owners may lack fields needed to deserialize TeamOwner. A successful
// same-pane claim can nevertheless backfill its socket. Keep the frozen owner
// identity (including recognized provider aliases); permit only absent
// transport metadata corroborated by that receipt.
#[cfg(unix)]
fn legacy_claim_backfills_topology(scope: &ResolvedScope, previous: &Value, next: &Value, receipt: &Value) -> bool {
    let Some(claim) = receipt.get("leader_claim_receipt") else { return false; };
    if claim.get("owner") != Some(&Value::Null)
        || previous["owner"]["pane_id"].as_str().is_none_or(str::is_empty)
        || (previous["owner_epoch"] != next["owner_epoch"]
            && !(previous["owner_epoch"].is_null() && next["owner_epoch"] == previous["owner"]["owner_epoch"]))
    { return false; }
    let Some(provider) = previous["owner"]["provider"].as_str()
        .and_then(crate::provider::wire::parse_provider) else { return false; };
    for value in [&next["owner"]["provider"], &claim["receiver"]["provider"]] {
        if !value.as_str().and_then(crate::provider::wire::parse_provider)
            .is_some_and(|current| crate::leader::provider_matches(provider, current))
        { return false; }
    }
    for key in ["pane_id", "owner_epoch", "leader_session_uuid"] {
        if previous["owner"][key] != claim["receiver"][key] { return false; }
    }
    for key in ["tmux_socket", "session_name"] {
        if !previous["owner"][key].is_null() && previous["owner"][key] != next["owner"][key] {
            return false;
        }
    }
    let mut compared = receipt.clone();
    compared["leader_claim_receipt"]["owner"] = previous["owner"].clone();
    // Compare the proven alias in the post-start spelling; otherwise the shared
    // exact fingerprint check would reject the same alias a second time.
    compared["leader_claim_receipt"]["owner"]["provider"] = next["owner"]["provider"].clone();
    claim_matches_topology(scope, next, &compared)
}

#[cfg(not(unix))]
pub(super) fn advance_topology(_plan: &mut Plan, _step: &Step, _receipt: &Value) -> Result<(), CliError> { Ok(()) }

#[cfg(unix)]
pub(super) fn advance_topology(plan: &mut Plan, step: &Step, receipt: &Value) -> Result<(), CliError> {
    let Step::StartAgent(args) = step else { return Ok(()); };
    let Some(previous) = plan.topology.as_ref() else { return Ok(()); };
    let selected = resolve_active_team_readonly(&plan.scope.workspace, plan.scope.team.as_deref(), SelectorMode::RuntimeOnly)?;
    if Some(selected.team_key.as_str()) != plan.scope.team.as_deref() || selected.run_workspace != plan.scope.workspace {
        return Err(refusal("canonical scope changed after startup"));
    }
    let next = topology(&selected.state);
    if next == *previous { return Ok(()); }
    if (next["owner"] != previous["owner"] || next["owner_epoch"] != previous["owner_epoch"])
        && (!(claim_matches_topology(&plan.scope, &next, receipt)
                || legacy_claim_backfills_topology(&plan.scope, previous, &next, receipt))
            || next["owner_epoch"].as_u64().unwrap_or(0) < previous["owner_epoch"].as_u64().unwrap_or(0))
    {
        return Err(refusal("owner changed during batch startup; inspect before continuing"));
    }
    if receipt.get("runtime").and_then(Value::as_str) != Some("contract") {
        let startup = &receipt["startup_receipt"];
        let row = &selected.state["agents"][&args.agent];
        let transport = checked(crate::lifecycle::restart::lifecycle_worker_tmux_backend_selection_for_state(&selected.run_workspace, &selected.state))?.backend;
        if receipt.get("ok").and_then(Value::as_bool) != Some(true)
            || receipt.get("status").and_then(Value::as_str) != Some("running")
            || receipt.get("agent_id").and_then(Value::as_str) != Some(args.agent.as_str())
            || receipt.get("target") != row.get("pane_id")
            || startup.get("workspace") != Some(&json!(plan.scope.workspace))
            || startup.get("team") != Some(&json!(selected.team_key))
            || startup.get("identity") != Some(&crate::lifecycle::legacy_start_identity(&selected.state, &args.agent))
            || !startup.get("endpoint").and_then(Value::as_str).zip(transport.tmux_endpoint().as_deref())
                .is_some_and(|(a, b)| crate::topology::same_endpoint(a, b))
            || observe(&selected, &args.agent, row)? != Observation::Live
        { return Err(refusal("legacy startup receipt changed before batch continuation")); }
        plan.topology = Some(next);
        return Ok(());
    }
    let backend = checked(crate::contract_runtime::backend::Backend::open_readonly(&plan.scope.workspace, &selected.team_key))?;
    let id = checked(team_agent_contract::contract::types::SeatId::new(&args.agent))?;
    let record = checked(backend.store.creation_receipt(&id, None))?
        .ok_or_else(|| refusal("missing native startup receipt"))?;
    let current = checked(backend.store.seat(&id))?.ok_or_else(|| refusal("started native seat disappeared"))?;
    if record.outcome != team_agent_contract::orchestration::store::Outcome::Committed
        || receipt.get("operation").and_then(Value::as_str) != Some(record.id.as_str())
        || current.identity != record.target.identity
        || receipt.get("generation") != Some(&json!(current.identity.generation.0))
    { return Err(refusal("native startup receipt changed before batch continuation")); }
    if next["tmux_socket"] == previous["tmux_socket"] && next["transport"] == previous["transport"] {
        plan.topology = Some(next);
        return Ok(());
    }
    let target = current.physical.as_ref().filter(|target| target.shared_endpoint)
        .ok_or_else(|| refusal("startup did not own shared topology recovery"))?;
    let transport = checked(crate::lifecycle::restart::lifecycle_worker_tmux_backend_selection_for_state(&selected.run_workspace, &selected.state))?.backend;
    let endpoint = transport.tmux_endpoint().ok_or_else(|| refusal("missing recovered endpoint"))?;
    let endpoint = if Path::new(&endpoint).is_absolute() { PathBuf::from(endpoint) }
        else { crate::tmux_backend::socket_path_for_name(&endpoint).ok_or_else(|| refusal("invalid recovered endpoint"))? };
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = std::fs::metadata(&endpoint)?;
    if endpoint.canonicalize()? != target.endpoint
        || !metadata.file_type().is_socket()
        || (metadata.dev(), metadata.ino()) != (target.socket_device, target.socket_inode)
    {
        return Err(refusal("recovered topology does not match the completed native startup"));
    }
    plan.topology = Some(next);
    Ok(())
}

pub(super) fn started_file_indices(plan: &Plan, step: &Step) -> Result<Vec<usize>, CliError> {
    let id = match step {
        Step::StartAgent(args) => AgentId::new(&args.agent),
        Step::UnifiedStart { request, .. } => request.agent.clone(),
        _ => return Ok(Vec::new()),
    };
    if plan.files.is_empty() || plan.topology.is_none() { return Ok(Vec::new()); }
    let selected = resolve_active_team_readonly(&plan.scope.workspace, plan.scope.team.as_deref(), SelectorMode::RuntimeOnly)?;
    let role = crate::lifecycle::launch::role_source::role_source_path(
        &selected.run_workspace, &selected.team_dir, &selected.state, &id);
    let spec = crate::model::paths::runtime_spec_path(&selected.run_workspace, &selected.team_key);
    let team = selected.team_dir.join("TEAM.md");
    Ok(plan.files.iter().enumerate().filter_map(|(index, (path, _))|
        (path != &team && (path == &role || path == &spec)).then_some(index)).collect())
}

// A new seat reserves its own spec row under the team spec lock. Recognize only
// additions made by that same reservation protocol; every other edit stays fenced.
fn only_peer_additions(before: &[u8], after: &[u8], id: &str) -> Option<bool> {
    let parse = |bytes: &[u8]| yaml::loads(std::str::from_utf8(bytes).ok()?).ok();
    let mut expected = parse(before)?;
    let actual = parse(after)?;
    let existing = expected.get("agents")?.as_list()?.len();
    let rows = actual.get("agents")?.as_list()?;
    if rows.len() <= existing { return Some(false); }
    for row in &rows[existing..] {
        let peer = row.get("id")?.as_str()?;
        if peer == id { return Some(false); }
        crate::lifecycle::launch::add_agent_state::inject_agent_into_spec(&mut expected, row.clone(), peer).ok()?;
    }
    Some(expected == actual)
}

pub(super) fn recheck(plan: &Plan, step: &Step, after_stop: bool) -> Result<(), CliError> {
    // Preview evidence is rechecked here; StartRequest repeats physical admission
    // and its incarnation/carrier check under the lower-layer seat lock.
    for (path, bytes) in &plan.files {
        let current = std::fs::read(path)?;
        if current != *bytes {
            if let Step::UnifiedStart { request, .. } = step {
                if !plan.expected.contains_key(request.agent.as_str())
                    && plan.scope.team.as_deref().is_some_and(|team| *path == crate::model::paths::runtime_spec_path(&plan.scope.workspace, team))
                    && only_peer_additions(bytes, &current, request.agent.as_str()) == Some(true)
                { continue; }
            }
            return Err(refusal(format!(
                "role/spec changed since planning: {}",
                path.display()
            )));
        }
    }
    if let Step::UnifiedStart { request, .. } = step {
        if plan.topology.is_none() {
            let path = crate::state::persist::runtime_state_path(&request.workspace);
            if !path.exists() { return Ok(()); }
            let raw = crate::state::persist::load_runtime_state_without_migrations(&request.workspace)?;
            let team = request.team.as_deref().unwrap_or("current");
            if raw.is_object() && team != "current"
                && !crate::lifecycle::launch::surface_has_runtime_team(&raw, team)
                && raw.get("teams").and_then(|teams| teams.get(team)).is_none()
                && crate::state::projection::team_state_key(&raw) != team {
                return Ok(());
            }
            return Err(refusal("team context appeared since planning; inspect status before retrying start"));
        }
    }
    if let Step::CreateTeam(args) = step {
        let role_dir = args.agents_dir.join("agents");
        let current: BTreeSet<_> = std::fs::read_dir(&role_dir)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|path| path.extension().is_some_and(|s| s == "md"))
            .collect();
        let planned: BTreeSet<_> = plan
            .files
            .iter()
            .map(|(path, _)| path)
            .filter(|path| path.parent() == Some(role_dir.as_path()))
            .cloned()
            .collect();
        if current != planned {
            return Err(refusal("creation roster changed since planning"));
        }
        return Ok(());
    }
    let selected = resolve_active_team_readonly(
        &plan.scope.workspace,
        plan.scope.team.as_deref(),
        SelectorMode::RuntimeOnly,
    )?;
    if Some(selected.team_key.as_str()) != plan.scope.team.as_deref()
        || selected.run_workspace != plan.scope.workspace
    {
        return Err(refusal("canonical scope changed"));
    }
    if plan
        .topology
        .as_ref()
        .is_some_and(|expected| topology(&selected.state) != *expected)
    {
        return Err(refusal("owner or transport binding changed since planning"));
    }
    let id = step.agent().map(AgentId::new);
    let owner_gate = if matches!(step, Step::Shutdown(_)) {
        crate::lifecycle::launch::ensure_stop_owner_allowed_for_state
    } else { crate::lifecycle::launch::ensure_owner_allowed_for_state };
    checked(owner_gate(&selected.state, id.as_ref()))?;
    let targets: Vec<_> = if let Some(id) = step.agent() {
        vec![id]
    } else {
        plan.expected.keys().map(String::as_str).collect()
    };
    for id in targets {
        let row = selected.state.get("agents").and_then(|a| a.get(id));
        if matches!(step, Step::UnifiedStart { .. }) && !plan.expected.contains_key(id) {
            if row.is_some() {
                return Err(refusal("agent was registered after planning"));
            }
            continue;
        }
        let row = row.ok_or_else(|| refusal("planned agent disappeared"))?;
        let expected = plan
            .expected
            .get(id)
            .ok_or_else(|| refusal("missing original incarnation"))?;
        if after_stop && matches!(plan.intent.verb, Verb::Start | Verb::Restart)
            && matches!(step, Step::StartAgent(_))
        {
            if !same_provider(provider(row), provider(expected))
                || row.get("generation").unwrap_or(&Value::Null)
                    != expected.get("generation").unwrap_or(&Value::Null)
                || observe(&selected, id, row)? != Observation::StoppedVerified
            {
                return Err(refusal(
                    "post-stop incarnation is not the planned stopped agent",
                ));
            }
        } else {
            let mut expected = expected.clone();
            let birth = expected.as_object_mut().and_then(|o| o.remove("_birth"));
            if relevant(row) != expected {
                return Err(refusal("planned agent incarnation changed"));
            }
            #[cfg(unix)]
            if let Some(birth) = birth {
                let pid = crate::lifecycle::carrier::pane_pid(row)
                    .ok_or_else(|| refusal("missing original carrier"))?;
                if json!(checked(
                    team_agent_contract::host::process::process_birth_identity(pid)
                )?) != birth
                {
                    return Err(refusal("carrier replaced since planning"));
                }
            }
        }
    }
    Ok(())
}
