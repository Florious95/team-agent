//! The seat start contract: resolve one declaration, then converge one owned seat.
use super::role_config::{self, RoleConfigPatch};
use super::{LifecycleError, QuickStartReport, StartAgentOutcome};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value as Yaml};
use crate::state::repository::{StateRepository, StateWriteIntent};
use crate::state::selector::{resolve_active_team_readonly, SelectedTeam, SelectorMode};
use crate::transport::Transport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPolicy {
    #[default]
    Preserve,
    Auto,
    Fresh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRequest {
    pub workspace: PathBuf,
    pub team: Option<String>,
    pub agent: AgentId,
    pub role_file: Option<PathBuf>,
    pub patch: RoleConfigPatch,
    pub session: SessionPolicy,
}

pub struct Declaration {
    pub source: Option<PathBuf>,
    pub destination: PathBuf,
    pub text: String,
    pub compiled: crate::compiler::CompiledRole,
    pub defaulted: Value,
}

fn refused(message: impl Into<String>) -> LifecycleError {
    LifecycleError::RequirementUnmet(message.into())
}
fn failed(error: impl std::fmt::Display) -> LifecycleError {
    LifecycleError::StatePersist(error.to_string())
}
fn rejected(error: impl std::fmt::Display) -> LifecycleError {
    refused(error.to_string())
}

#[cfg(unix)]
fn rejected_native(
    error: crate::contract_runtime::backend::BackendError,
    selected: &SelectedTeam,
    seat: &str,
) -> LifecycleError {
    if matches!(error, crate::contract_runtime::backend::BackendError::AuthorityLost { .. }) {
        return refused(crate::contract_runtime::backend::authority_recovery_action(
            &selected.run_workspace, &selected.team_key, seat,
        ));
    }
    rejected(error)
}

/// Defaults are applied once, and only to genuinely omitted declaration values.
pub fn resolve(
    request: &StartRequest,
    selected: Option<&SelectedTeam>,
) -> Result<Declaration, LifecycleError> {
    role_config::validate_id(&request.agent)?;
    if selected.is_some_and(|selected| {
        selected.state["agents"]
            .get(request.agent.as_str())
            .is_none()
            && selected
                .state
                .get("agent_lifecycle")
                .and_then(|history| history.get(request.agent.as_str()))
                .is_some_and(|entry| entry.get("state").and_then(Value::as_str) != Some("retired"))
    }) {
        return Err(refused(format!(
            "agent {} has unrecognized lifecycle history; run `{}` before re-admission",
            request.agent,
            status_command(request)
        )));
    }
    let directory = selected
        .map(|s| s.team_dir.as_path())
        .unwrap_or(&request.workspace);
    let destination = directory
        .join("agents")
        .join(format!("{}.md", request.agent));
    let source = if let Some(source) = &request.role_file {
        Some(source.clone())
    } else if destination.try_exists().map_err(rejected)? {
        Some(destination.clone())
    } else if let Some(selected) =
        selected.filter(|s| s.state["agents"].get(request.agent.as_str()).is_some())
    {
        Some(super::launch::role_source::resolve_role_source(
            &selected.run_workspace,
            &selected.team_dir,
            &selected.state,
            &request.agent,
        )?)
    } else {
        None
    };
    let mut original = source
        .as_ref()
        .map(|path| std::fs::read_to_string(path).map_err(|error| {
            rejected(format!("cannot read role file `{}`: {error}", path.display()))
        }))
        .transpose()?
        .unwrap_or_default();
    let (mut meta, body) = role_config::role_parts(&original)?;
    if let Yaml::Map(fields) = &meta {
        let mut names = std::collections::BTreeSet::new();
        for (name, value) in fields {
            if !names.insert(name) {
                return Err(refused(format!("duplicate role field: {name}")));
            }
            if matches!(name.as_str(), "provider" | "name" | "agent_id")
                && value.as_str().is_none_or(|value| value.trim().is_empty())
            {
                return Err(refused(format!("invalid role field: {name}")));
            }
            if matches!(name.as_str(), "model" | "effort" | "profile")
                && !matches!(value, Yaml::Null)
                && value.as_str().is_none_or(|value| value.trim().is_empty())
            {
                return Err(refused(format!("invalid role field: {name}")));
            }
            if name == "dangerously_skip_permissions"
                && !matches!(value, Yaml::Bool(_))
            {
                return Err(refused(format!("{name} must be a boolean")));
            }
        }
    }
    let previous = selected
        .and_then(|s| s.state["agents"].get(request.agent.as_str()))
        .and_then(|row| row["provider"].as_str());
    let desired = request
        .patch
        .provider
        .as_deref()
        .or_else(|| meta.get("provider").and_then(Yaml::as_str));
    if previous
        .zip(desired)
        .is_some_and(|(old, new)| !same_provider(old, new))
        && previous
            .zip(meta.get("provider").and_then(Yaml::as_str))
            .is_some_and(|(old, base)| same_provider(old, base))
    {
        // A provider switch cannot accidentally carry the old provider's model,
        // effort or credentials policy. Explicit new CLI values are applied next.
        if let Yaml::Map(fields) = &mut meta {
            fields.retain(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "model" | "effort" | "profile" | "auth_mode" | "contract_runtime" | "cli_args"
                )
            });
        }
        original = format!(
            "---\n{}---\n{}",
            super::launch::role_source::dump_role_frontmatter(&meta),
            body
        );
    }
    let mut patch = request.patch.clone();
    let mut defaulted = Vec::new();
    if patch.provider.is_none() && meta.get("provider").and_then(Yaml::as_str).is_none() {
        let provider = selected
            .and_then(|s| {
                s.state["agents"][request.agent.as_str()]["provider"]
                    .as_str()
                    .or_else(|| {
                        s.state
                            .pointer("/team_owner/provider")
                            .and_then(Value::as_str)
                    })
            })
            .filter(|provider| known_provider(provider))
            .map(str::to_owned)
            .or_else(|| crate::state::caller::resolve(&request.workspace).ok()
                .filter(|caller| caller.terminal.is_some() || caller.managed_team.is_some())
                .map(|caller| crate::provider::wire::provider_wire(caller.launch_provider().0).to_string()))
            .unwrap_or_else(|| "pi".to_string());
        defaulted.push("provider");
        patch.provider = Some(provider);
    }
    if patch.bypass.is_none() && meta.get("dangerously_skip_permissions").is_none() {
        patch.bypass = Some(false);
        defaulted.push("bypass");
    }
    if patch.model.is_none() && meta.get("model").is_none() {
        defaulted.push("model");
    }
    if patch.effort.is_none() && meta.get("effort").is_none() {
        defaulted.push("effort");
    }
    let text = role_config::patched_role(&original, &request.agent, &patch, source.is_none())?;
    let team_meta = if directory.join("TEAM.md").try_exists().map_err(rejected)? {
        crate::compiler::read_front_matter(&directory.join("TEAM.md"))
            .map_err(rejected)?
            .0
    } else {
        Yaml::Map(Vec::new())
    };
    let compiled = crate::compiler::compile_role_text(
        &destination,
        &text,
        &team_meta,
        &request.workspace.to_string_lossy(),
    )
    .map_err(rejected)?;
    if !known_provider(provider(&compiled.agent)) {
        return Err(refused("unknown provider in the effective declaration"));
    }
    if compiled.id != request.agent.as_str() {
        return Err(refused(
            "role identity does not match the requested agent id",
        ));
    }
    // Only linked roles preserve their bytes for semantic no-ops. Regular role
    // files retain the existing normalization/default-materialization contract.
    let text = if std::fs::symlink_metadata(&destination).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        std::fs::read_to_string(&destination).ok().filter(|current| {
            crate::compiler::compile_role_text(
                &destination, current, &team_meta, &request.workspace.to_string_lossy(),
            ).is_ok_and(|previous| role_config::to_json(&previous.agent) == role_config::to_json(&compiled.agent))
        }).unwrap_or(text)
    } else { text };
    Ok(Declaration {
        source,
        destination,
        text,
        compiled,
        defaulted: json!(defaulted),
    })
}

fn known_provider(provider: &str) -> bool {
    #[cfg(unix)]
    if crate::contract_runtime::registry::declared(provider).is_some() {
        return true;
    }
    crate::provider::wire::parse_provider(provider).is_some()
}
fn provider(agent: &Yaml) -> &str {
    agent.get("provider").and_then(Yaml::as_str).unwrap_or("")
}
pub(super) fn same_provider(left: &str, right: &str) -> bool {
    if let (Some(left), Some(right)) = (
        crate::provider::wire::parse_provider(left),
        crate::provider::wire::parse_provider(right),
    ) {
        return left == right;
    }
    #[cfg(unix)]
    {
        crate::contract_runtime::registry::same_provider(left, right)
    }
    #[cfg(not(unix))]
    {
        left == right
    }
}
fn native(provider: &str) -> bool {
    #[cfg(unix)]
    {
        crate::contract_runtime::registry::declared(provider).is_some()
    }
    #[cfg(not(unix))]
    {
        let _ = provider;
        false
    }
}

pub(crate) fn command_arg(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./:@+=".contains(&byte))
    {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

pub fn status_command(request: &StartRequest) -> String {
    scoped_seat_command(request, "status")
}

pub(crate) fn unverified_start_guidance(
    request: &StartRequest,
    row: &Value,
    observation: super::seat_observation::SeatObservation,
) -> String {
    let detail = super::carrier::pane_pid(row)
        .map(|pid| super::carrier::observe(row, pid).detail)
        .unwrap_or_else(|| "recorded carrier PID is missing or invalid".into());
    let (action, command, before) = if observation == super::seat_observation::SeatObservation::NativeReconcile {
        ("stop the scoped seat with", scoped_seat_command(request, "stop"), "applying changes or starting fresh")
    } else {
        ("inspect with", status_command(request), "retrying")
    };
    format!("agent ownership/liveness is unverified: {detail}; no unique live pane/carrier ownership match; {action} `{command}` before {before}")
}

fn scoped_seat_command(request: &StartRequest, action: &str) -> String {
    let mut command = format!(
        "team-agent {action} {} --workspace {}",
        command_arg(request.agent.as_str()),
        command_arg(&request.workspace.to_string_lossy())
    );
    if let Some(team) = &request.team {
        command.push_str(&format!(" --team {}", command_arg(team)));
    }
    command
}

fn managed_role(request: &StartRequest) -> PathBuf {
    let directory = crate::state::node_owner::select(&request.workspace, request.team.as_deref())
        .map(|selected| selected.team_dir).unwrap_or_else(|| bootstrap_directory(request));
    directory.join("agents").join(format!("{}.md", request.agent))
}

fn fresh_command(request: &StartRequest) -> String {
    let mut args = vec![
        "team-agent".into(),
        "start".into(),
        request.agent.to_string(),
    ];
    for (flag, value) in [
        ("--provider", &request.patch.provider),
        ("--model", &request.patch.model),
        ("--effort", &request.patch.effort),
        ("--profile", &request.patch.profile),
    ] {
        if let Some(value) = value {
            args.extend([flag.into(), value.clone()]);
        }
    }
    if let Some(bypass) = request.patch.bypass {
        args.extend(["--bypass".into(), bypass.to_string()]);
    }
    if let Some(source) = &request.role_file {
        let path = if crate::state::node_owner::caller().is_some() { managed_role(request) } else { source.clone() };
        args.extend(["--role-file".into(), path.to_string_lossy().into_owned()]);
    }
    args.extend([
        "--workspace".into(),
        request.workspace.to_string_lossy().into_owned(),
    ]);
    if let Some(team) = &request.team {
        args.extend(["--team".into(), team.clone()]);
    }
    args.extend(["--session".into(), "fresh".into()]);
    args.iter()
        .map(|arg| command_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone)]
pub struct StartDescription {
    pub op: &'static str,
    pub creates_team: bool,
    pub declaration: Value,
    pub defaulted: Value,
}

/// The same pure declaration/state decision serves CLI preview and locked execution.
#[cfg(test)]
pub fn describe(
    request: &StartRequest,
    selected: Option<&SelectedTeam>,
    live: bool,
) -> Result<StartDescription, LifecycleError> {
    let resolved = resolve(request, selected)?;
    preflight(request, selected, &resolved)?;
    describe_resolved(request, selected, live, &resolved)
}

pub(crate) fn describe_resolved(
    request: &StartRequest,
    selected: Option<&SelectedTeam>,
    live: bool,
    resolved: &Declaration,
) -> Result<StartDescription, LifecycleError> {
    let desired = &resolved.compiled.agent;
    let mut declaration = json!({
        "provider":provider(desired),
        "model":desired.get("model").map(role_config::to_json),
        "effort":desired.get("effort").map(role_config::to_json),
        "bypass":desired.get("dangerously_skip_permissions").map(role_config::to_json).unwrap_or(json!(false)),
    });
    if let Some(args) = desired.get("cli_args") {
        declaration["cli_args"] = role_config::to_json(args);
    }
    let row = selected.and_then(|s| s.state["agents"].get(request.agent.as_str()));
    let op = if let (Some(selected), Some(row)) = (selected, row) {
        let migration = !same_provider(row["provider"].as_str().unwrap_or(""), provider(desired));
        if live {
            let spec = if selected
                .spec_path
                .as_ref()
                .is_some_and(|path| path.is_file())
            {
                role_config::read_spec(selected)?
            } else {
                super::restart::compile_runtime_spec_from_roles(
                    &selected.run_workspace,
                    &selected.team_key,
                    &selected.state,
                )?
            };
            let old = spec.get("agents").and_then(Yaml::as_list).and_then(|rows| {
                rows.iter().find(|row| {
                    row.get("id").and_then(Yaml::as_str) == Some(request.agent.as_str())
                })
            });
            let changed = old.is_none_or(|old| {
                !same_provider(provider(old), provider(desired))
                    || [
                        "model",
                        "effort",
                        "cli_args",
                        "dangerously_skip_permissions",
                        "profile",
                        "system_prompt",
                        "communication_mode",
                    ]
                    .iter()
                    .any(|key| old.get(key) != desired.get(key))
            });
            if changed || row["cli_args"] != declaration["cli_args"] || request.session == SessionPolicy::Fresh {
                return Err(refused(format!("agent {} is running; run `team-agent stop {}` before changing its configuration or session", request.agent, request.agent)));
            }
            "already_running"
        } else if migration {
            if request.session != SessionPolicy::Fresh {
                return Err(refused(format!("provider_change_requires_fresh: run `{}` to retain the logical seat and history; retain any explicit role instructions from the original request", fresh_command(request))));
            }
            "provider_changed"
        } else if request.session == SessionPolicy::Fresh {
            "fresh"
        } else {
            "resumed"
        }
    } else if resolved.source.is_some() {
        "adopted"
    } else {
        "created"
    };
    let op = if op == "resumed"
        && continuation_admission(request, selected, resolved)?
            .is_some_and(|(_, mode)| mode != super::StartMode::Resumed)
    {
        "fresh"
    } else {
        op
    };
    #[cfg(unix)]
    let op =
        match selected.filter(|_| op == "resumed" && native(provider(&resolved.compiled.agent))) {
            Some(selected) => {
                let id = team_agent_contract::contract::types::SeatId::new(request.agent.as_str())
                    .map_err(rejected)?;
                if crate::contract_runtime::backend::seat_authority_absent(
                    &selected.run_workspace,
                    &selected.team_key,
                    &id,
                )
                .map_err(|error| rejected_native(error, selected, request.agent.as_str()))?
                {
                    "fresh"
                } else {
                    op
                }
            }
            None => op,
        };
    Ok(StartDescription {
        op,
        creates_team: selected.is_none_or(|team| !super::launch::surface_has_runtime_team(&team.state, &team.team_key)),
        declaration,
        defaulted: resolved.defaulted.clone(),
    })
}

/// Read-only continuation admission. Preserve verified context when possible;
/// a contextless or non-resumable legacy seat starts fresh, with an honest receipt.
fn continuation_admission(
    request: &StartRequest,
    selected: Option<&SelectedTeam>,
    declaration: &Declaration,
) -> Result<Option<(Value, super::StartMode)>, LifecycleError> {
    if request.session == SessionPolicy::Fresh || native(provider(&declaration.compiled.agent)) {
        return Ok(None);
    }
    let Some(selected) = selected else {
        return Ok(None);
    };
    let Some(old) = selected
        .state
        .get("agents")
        .and_then(|agents| agents.get(request.agent.as_str()))
    else {
        return Ok(None);
    };
    if !same_provider(
        old.get("provider").and_then(Value::as_str).unwrap_or("pi"),
        provider(&declaration.compiled.agent),
    ) {
        return Ok(None);
    }
    // Matching live starts are no-ops; they do not require a captured transcript.
    let dead = super::carrier::pane_pid(old).filter(|pid| *pid > 1)
        .is_some_and(|pid| super::carrier::observe(old, pid).state.gone());
    if old.get("status").and_then(Value::as_str) == Some("running") && !dead {
        return Ok(None);
    }
    for field in [
        "session_id",
        "_pending_session_id",
        "rollout_path",
        "spawn_cwd",
        "last_result_at",
    ] {
        if old
            .get(field)
            .is_some_and(|value| !value.is_null() && !value.is_string())
        {
            return Err(refused(format!("invalid continuation metadata: {field}")));
        }
    }
    if super::restart::classify_first_send_at(old.get("first_send_at").unwrap_or(&Value::Null))
        == super::FirstSendAtState::Corrupt
    {
        return Err(refused("invalid first_send_at metadata"));
    }
    if old
        .get("task_prompt_delivered")
        .is_some_and(|value| !value.is_null() && !value.is_boolean())
    {
        return Err(refused("invalid task_prompt_delivered metadata"));
    }
    let provider = crate::provider::wire::parse_provider(provider(&declaration.compiled.agent))
        .ok_or_else(|| refused("unsupported continuation provider"))?;
    if !crate::provider::get_adapter(provider).caps().resume {
        return Ok(Some((old.clone(), super::StartMode::Fresh)));
    }
    let row = crate::provider::session::capture::captured_start_row(
        &selected.state,
        request.agent.as_str(),
    )
    .map_err(rejected)?;
    let session = row
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(crate::provider::SessionId::new);
    let rollout = row
        .get("rollout_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(crate::provider::RolloutPath::new);
    let backing = session.as_ref().is_some_and(|session| {
        super::restart::surface_resume_backing_probe(
            &selected.run_workspace,
            &request.agent,
            &row,
            provider,
            session,
            rollout.as_ref(),
        )
        .0
    });
    let identity = super::restart::session_identity_probe_for_agent_with_fork_ancestry(
        &selected.run_workspace,
        &selected.state,
        &request.agent,
        &row,
        provider,
        rollout.as_ref(),
    );
    let resumable = backing
        && identity.identity_ok != Some(false)
        && row.get("attribution_ambiguous").and_then(Value::as_bool) != Some(true)
        && row.get("capture_state").and_then(Value::as_str) != Some("attribution_ambiguous");
    let mode = if resumable {
        super::StartMode::Resumed
    } else if super::restart::restart_agent_never_captured(&row, None)
        || request.session == SessionPolicy::Auto
    {
        super::StartMode::Fresh
    } else {
        return Err(refused(format!("session_preserve_unavailable: {} has no verified resumable backing; retain its history and retry capture, or explicitly run `team-agent start {} --workspace {} --team {} --session fresh`",
                request.agent, command_arg(request.agent.as_str()), command_arg(&selected.run_workspace.to_string_lossy()), command_arg(&selected.team_key))));
    };
    Ok(Some((row, mode)))
}

/// Pure target-specific native admission; never launch or repair a peer.
pub(crate) fn preflight(
    request: &StartRequest,
    selected: Option<&SelectedTeam>,
    declaration: &Declaration,
) -> Result<(), LifecycleError> {
    #[cfg(unix)]
    if let Some(selected) = selected {
        let row = &selected.state["agents"][request.agent.as_str()];
        if crate::contract_runtime::framework::is_contract(row) && row["status"] == "running" {
            use super::seat_observation::{observe, SeatObservation};
            match observe(selected, request.agent.as_str(), row)? {
                SeatObservation::Live => return describe_resolved(request, Some(selected), true, declaration).map(|_| ()),
                unverified @ (SeatObservation::NativeReconcile | SeatObservation::Unknown) =>
                    return Err(refused(unverified_start_guidance(request, row, unverified))),
                _ => {}
            }
        }
    }
    let metadata = match std::fs::symlink_metadata(&declaration.destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(rejected(error)),
    };
    if metadata.is_some_and(|metadata| metadata.file_type().is_symlink())
        && !std::fs::read(&declaration.destination).is_ok_and(|bytes| bytes == declaration.text.as_bytes())
    {
        let target = declaration.destination.canonicalize().or_else(|_| {
            std::fs::read_link(&declaration.destination)
                .map(|target| declaration.destination.with_file_name(target))
        }).map_err(rejected)?;
        return Err(refused(format!(
            "refusing to replace symlink: {}; edit {} directly and rerun start {}",
            command_arg(&declaration.destination.to_string_lossy()),
            command_arg(&target.to_string_lossy()), command_arg(request.agent.as_str()),
        )));
    }
    if selected
        .and_then(|selected| {
            selected.state["agents"][request.agent.as_str()].get("session_history")
        })
        .is_some_and(|history| !history.is_null() && !history.is_array())
    {
        return Err(refused(
            "invalid session history; refusing to replace retained context",
        ));
    }
    #[cfg(unix)]
    if let Some(selected) = selected.filter(|selected| {
        native(provider(&declaration.compiled.agent))
            || crate::contract_runtime::framework::is_contract(&selected.state["agents"][request.agent.as_str()])
    }) {
        crate::contract_runtime::backend::authority_check(&selected.run_workspace, &selected.team_key)
            .map_err(|error| rejected_native(error, selected, request.agent.as_str()))?;
    }
    #[cfg(unix)]
    if native(provider(&declaration.compiled.agent)) {
        let (meta, _) = role_config::role_parts(&declaration.text)?;
        if meta
            .get("profile")
            .is_some_and(|value| !matches!(value, Yaml::Null))
            || meta
                .get("auth_mode")
                .and_then(Yaml::as_str)
                .is_some_and(|mode| mode != "subscription")
        {
            return Err(refused("contract native providers use an existing subscription; API/profile mappings are unavailable"));
        }
        if meta.get("model").and_then(Yaml::as_str).is_none() {
            return Err(refused("this native provider requires an explicit --model"));
        }
        let args = crate::native_args::from_yaml(&declaration.compiled.agent).map_err(rejected)?;
        crate::native_args::contract(provider(&declaration.compiled.agent), request.agent.as_str(),
            &request.workspace, &args).map_err(rejected)?;
        // Bootstrap has no full-team preflight before its first lock.
        let id = team_agent_contract::contract::types::ProviderId::new(provider(&declaration.compiled.agent))
            .map_err(rejected)?;
        crate::contract_runtime::backend::preflight_structured(&id, &request.workspace)
            .map_err(rejected)?;
        if let Some(selected) =
            selected.filter(|selected| !super::launch::surface_is_leader_bootstrap(&selected.state))
        {
            if selected
                .spec_path
                .as_ref()
                .is_some_and(|path| path.is_file())
            {
                let spec = role_config::read_spec(selected)?;
                crate::model::spec::validate_spec_with_roster(
                    &spec,
                    &selected.run_workspace,
                    crate::model::spec::RosterKind::Persisted,
                )
                .map_err(rejected)?;
            }
            let config = crate::contract_runtime::config::read_start_declaration(
                &selected.run_workspace,
                &selected.team_dir,
                &selected.team_key,
                &declaration.destination,
                &declaration.text,
                request.agent.as_str(),
            )
            .map_err(rejected)?
            .ok_or_else(|| refused("native role is missing from its team declaration"))?;
            let row = &selected.state["agents"][request.agent.as_str()];
            // Discovery runs provider commands. Do not pay their timeout for a
            // fresh start that cannot displace this incumbent in the first place.
            if request.session == SessionPolicy::Fresh && row["contract_instance"].is_string()
                && row["status"] != "stopped" {
                use super::seat_observation::{observe, SeatObservation};
                if let observation @ (SeatObservation::NativeReconcile | SeatObservation::Unknown) =
                    observe(selected, request.agent.as_str(), row)? {
                    return Err(refused(unverified_start_guidance(request, row, observation)));
                }
            }
            crate::contract_runtime::backend::preflight(&config).map_err(rejected)?;
            if row.is_object()
                && row["contract_instance"].is_null()
                && same_provider(
                    row["provider"].as_str().unwrap_or(""),
                    provider(&declaration.compiled.agent),
                )
            {
                let role = config
                    .roles
                    .iter()
                    .find(|role| role.id.as_str() == request.agent.as_str())
                    .ok_or_else(|| refused("native role is missing"))?;
                native_continuation_admission(request, selected, role)?;
            }
        }
    }
    #[cfg(unix)]
    if !native(provider(&declaration.compiled.agent)) {
        if let Some(selected) = selected {
            let id = team_agent_contract::contract::types::SeatId::new(request.agent.as_str())
                .map_err(rejected)?;
            if (request.session != SessionPolicy::Fresh
                || selected.state["agents"][request.agent.as_str()]["contract_instance"]
                    .as_str()
                    .is_none())
                && !crate::contract_runtime::backend::seat_authority_absent(
                    &selected.run_workspace,
                    &selected.team_key,
                    &id,
                )
                .map_err(|error| rejected_native(error, selected, request.agent.as_str()))?
            {
                return Err(refused("native authority still owns this seat; reconcile or stop that native attempt before starting a legacy provider"));
            }
        }
    }
    continuation_admission(request, selected, declaration)?;
    let _ = (request, selected, declaration);
    Ok(())
}

fn incarnation(selected: &SelectedTeam, id: &AgentId) -> Value {
    let row = &selected.state["agents"][id.as_str()];
    let identity = [
        "instance_id",
        "contract_instance",
        "generation",
        "pi_rpc",
        "cli_args",
        "provider",
        "pane_id",
        "window",
        "tmux_session",
        "session_id",
        "pane_pid",
        "pane_birth_identity",
        "process_id",
        "pid",
        "spawn_epoch",
        "spawned_at",
    ]
    .into_iter()
    .map(|key| {
        (
            key.to_string(),
            row.get(key).cloned().unwrap_or(Value::Null),
        )
    })
    .collect::<serde_json::Map<_, _>>();
    let owner = [
        "pane_id",
        "provider",
        "owner_epoch",
        "machine_fingerprint",
        "leader_session_uuid",
        "tmux_socket",
        "session_name",
    ]
    .into_iter()
    .map(|key| {
        (
            key.to_string(),
            selected.state["team_owner"]
                .get(key)
                .cloned()
                .unwrap_or(Value::Null),
        )
    })
    .collect::<serde_json::Map<_, _>>();
    json!({"agent": identity, "owner": owner, "transport": selected.state.get("transport"), "tmux_socket": selected.state.get("tmux_socket"), "owner_epoch": selected.state.get("owner_epoch")})
}

fn carrier_birth(selected: &SelectedTeam, id: &AgentId) -> Result<Value, LifecycleError> {
    #[cfg(unix)]
    if let Some(pid) = super::carrier::pane_pid(&selected.state["agents"][id.as_str()])
        .filter(|pid| *pid > 1)
    {
        let observation = super::carrier::observe(&selected.state["agents"][id.as_str()], pid);
        if observation.state.gone() { return Ok(Value::Null); }
        if observation.state == super::carrier::CarrierState::Unknown {
            return Err(refused(observation.detail));
        }
        return Ok(json!(observation.birth));
    }
    let _ = (selected, id);
    Ok(Value::Null)
}

fn select_for_start(request: &StartRequest, workspace: &Path) -> Result<Option<SelectedTeam>, LifecycleError> {
    let selected = if crate::state::persist::runtime_state_path(workspace).is_file() {
        let raw = crate::state::persist::load_runtime_state_without_migrations(workspace)
            .map_err(rejected)?;
        if !raw.is_object() || raw.get("teams").is_some_and(|teams| !teams.is_object()) {
            return Err(refused(
                "invalid runtime state; creation is not a repair fallback",
            ));
        }
        let new_team = request.team.as_deref().is_some_and(|team| {
            !(team == "current"
                || super::launch::surface_has_runtime_team(&raw, team)
                || crate::state::projection::team_state_key(&raw) == team
                    && super::launch::surface_is_leader_bootstrap(&raw)
                || raw.get("teams")
                    .and_then(|teams| teams.get(team))
                    .is_some_and(super::launch::surface_is_leader_bootstrap))
        });
        if new_team {
            None
        } else {
            Some(
                resolve_active_team_readonly(
                    workspace,
                    request.team.as_deref(),
                    SelectorMode::RuntimeOnly,
                )
                .map_err(rejected)?,
            )
        }
    } else {
        let runtime = workspace.join(".team/runtime");
        if workspace.join("team.spec.yaml").is_file()
            || (runtime.is_dir()
                && std::fs::read_dir(&runtime).map_err(rejected)?.any(|entry| {
                    entry.is_ok_and(|entry| entry.path().join("team.spec.yaml").is_file())
                }))
        {
            return Err(refused(
                "runtime spec exists without its state; repair ownership before starting",
            ));
        }
        None
    };
    if let Some(selected) = &selected {
        super::launch::ensure_owner_allowed_for_state(&selected.state, Some(&request.agent))?;
    }
    Ok(selected)
}

pub(crate) fn creation_guard(request: &StartRequest) -> Result<Option<super::lock::LifecycleLockGuard>, LifecycleError> {
    let workspace = crate::model::paths::canonical_run_workspace(&request.workspace).map_err(rejected)?;
    super::lock::team_creation_guard(&workspace, request.team.as_deref(), || {
        let selected = select_for_start(request, &workspace)?;
        let declaration = resolve(request, selected.as_ref())?;
        preflight(request, selected.as_ref(), &declaration)?;
        preflight_bootstrap(&declaration.text)
    })
}

/// Run preview without a lock/write; real admission is re-resolved under the seat lock.
pub fn start(request: &StartRequest, dry_run: bool) -> Result<Value, LifecycleError> {
    let workspace = crate::model::paths::canonical_run_workspace(&request.workspace).map_err(rejected)?;
    let _creation = if dry_run { None } else { creation_guard(request)? };
    let selected = select_for_start(request, &workspace)?;
    if dry_run {
        return converge(request, selected.as_ref(), true);
    }
    // Refuse invalid declarations before creating a lock file; converge revalidates under lock.
    resolve(request, selected.as_ref())?;
    match selected.as_ref() {
        Some(selected)
            if super::launch::surface_has_runtime_team(&selected.state, &selected.team_key) =>
        {
            let identity = incarnation(selected, &request.agent);
            let birth = carrier_birth(selected, &request.agent)?;
            role_config::with_selected(selected, &request.agent, |current| {
                if incarnation(current, &request.agent) != identity
                    || carrier_birth(current, &request.agent)? != birth
                {
                    return Err(refused(format!(
                        "agent incarnation/carrier changed during admission; run `{}`",
                        status_command(request)
                    )));
                }
                if let Some(live) = super::seat_observation::live_station_row(current, request.agent.as_str(), &current.state["agents"][request.agent.as_str()])? {
                    let repaired = publish_live_row(current, request.agent.as_str(), live)?;
                    return converge(request, Some(&repaired), false);
                }
                converge(request, Some(current), false)
            })
        }
        selected => {
            let _lock =
                super::lock::acquire_seat_lifecycle_lock(super::lock::LifecycleLockRequest {
                    workspace: &workspace,
                    operation: "unified-start",
                    team: request.team.as_deref(),
                    agent_id: Some(&request.agent),
                })?;
            converge(request, selected, false)
        }
    }
}

fn publish_live_row(current: &SelectedTeam, id: &str, live: Value) -> Result<SelectedTeam, LifecycleError> {
    let mut repaired = current.clone();
    repaired.state["agents"][id] = live;
    crate::station::projection::publish(&current.run_workspace, &mut repaired.state, &current.team_key, &[id])
        .map_err(rejected)?;
    StateRepository::new(&current.run_workspace)
        .commit(StateWriteIntent::StartAgent { team_key: &current.team_key, agent_id: id },
            |state| state["agents"][id] = repaired.state["agents"][id].clone())
        .map_err(rejected)?;
    Ok(repaired)
}

fn converge(
    request: &StartRequest,
    selected: Option<&SelectedTeam>,
    dry_run: bool,
) -> Result<Value, LifecycleError> {
    let declaration = resolve(request, selected)?;
    preflight(request, selected, &declaration)?;
    // Restore the retained physical owner's receiver before the first worker
    // changes shutdown to alive. Never admit an alive team on a bare anchor.
    #[cfg(unix)]
    let renewed;
    #[cfg(unix)]
    let selected = if let Some(s) = selected.filter(|s| {
        !dry_run
            && s.state["status"] == "shutdown"
            && s.state["leader_receiver"].is_null()
            && s.state["team_owner"]["host"].is_string()
    }) {
        crate::leader::start::rpc::process::renew(&s.run_workspace, &s.team_key)
            .map_err(refused)?;
        renewed = crate::state::selector::resolve_active_team_readonly(
            &s.run_workspace,
            Some(&s.team_key),
            crate::state::selector::SelectorMode::RuntimeOnly,
        )
        .map_err(failed)?;
        if renewed.state["team_owner"] != s.state["team_owner"] {
            return Err(refused("leader owner changed during start"));
        }
        Some(&renewed)
    } else {
        selected
    };
    let mut result = json!({"ok":true,"action":"start","agent_id":request.agent.as_str(),
        "defaulted":declaration.defaulted,"session_policy":request.session,"dry_run":dry_run});
    let row = selected.and_then(|s| s.state["agents"].get(request.agent.as_str()));
    if let (Some(selected), Some(row)) = (selected, row) {
        let transport = super::restart::lifecycle_worker_tmux_backend_selection_for_state(
            &selected.run_workspace,
            &selected.state,
        )?
        .backend;
        use super::seat_observation::SeatObservation;
        let live = match super::seat_observation::observe(selected, request.agent.as_str(), row)? {
            SeatObservation::Live => true,
            SeatObservation::StoppedVerified | SeatObservation::Unstarted => false,
            SeatObservation::ProviderExited => {
                result["status"] = json!(if dry_run { "planned" } else { "recovering" });
                if dry_run { return Ok(result); }
                #[cfg(unix)]
                if crate::contract_runtime::framework::is_contract(row) {
                    crate::contract_runtime::commands::stop_agent(&selected.run_workspace, Some(&selected.team_key), request.agent.as_str())
                        .map_err(failed)?.ok_or_else(|| refused("native stop was not confirmed"))?;
                } else {
                    super::restart::stop_agent(&selected.run_workspace, &request.agent, Some(&selected.team_key))?;
                }
                #[cfg(not(unix))]
                super::restart::stop_agent(&selected.run_workspace, &request.agent, Some(&selected.team_key))?;
                let refreshed = crate::state::selector::resolve_active_team_readonly(
                    &selected.run_workspace, Some(&selected.team_key), crate::state::selector::SelectorMode::RuntimeOnly,
                ).map_err(failed)?;
                let mut recovery = request.clone();
                // An exited native carrier can predate its first session observation.
                // Resume any binding the runtime can prove; there is no recorded
                // conversation to discard if it must launch this seat anew.
                if native(provider(&declaration.compiled.agent)) && recovery.session == SessionPolicy::Preserve
                    && row["session_observation"] == "unobserved" && row["session_id"].is_null()
                {
                    recovery.session = SessionPolicy::Auto;
                }
                let mut restarted = converge(&recovery, Some(&refreshed), false)?;
                if native(provider(&declaration.compiled.agent)) && restarted["ok"] == true {
                    restarted["status"] = json!("recovering");
                }
                return Ok(restarted);
            }
            observation @ (SeatObservation::NativeReconcile | SeatObservation::Unknown) => {
                return Err(refused(unverified_start_guidance(request, row, observation)))
            }
        };
        let description = describe_resolved(request, Some(selected), live, &declaration)?;
        result["op"] = json!(description.op);
        result["declaration"] = description.declaration;
        if live {
            if !dry_run && super::seat_observation::retained_restart_pane(row) {
                let mut running = row.clone();
                running["status"] = json!("running");
                publish_live_row(selected, request.agent.as_str(), running)?;
            }
            result["status"] = json!("already_running");
            return Ok(result);
        }
        if !native(row["provider"].as_str().unwrap_or("")) {
            if let Some(orphan) =
                super::restart::live_agent_target(&selected.state, &request.agent, &transport)?
            {
                // Only StoppedVerified/Unstarted reach here. A plain rerun may
                // replace an uncommitted pane, never adopt it or a possible carrier.
                let carrier_gone = row.get("pane_pid").is_none_or(Value::is_null)
                    || super::carrier::pane_pid(row)
                        .is_some_and(|pid| super::carrier::observe(row, pid).state.gone());
                let unchanged = request.patch == RoleConfigPatch::default()
                    && std::fs::read(&declaration.destination)
                        .is_ok_and(|bytes| bytes == declaration.text.as_bytes())
                    && role_config::read_spec(selected).is_ok_and(|spec| {
                        spec.get("agents").and_then(Yaml::as_list).is_some_and(|agents| {
                            agents.iter().any(|agent| agent == &declaration.compiled.agent)
                        })
                    });
                if carrier_gone && unchanged {
                    if let Some(seat) = crate::station::projection::target(&selected.run_workspace, &selected.team_key, request.agent.as_str())
                        .map_err(rejected)?.filter(|seat| seat.phase == "ready" && seat.desired == "running") {
                        // A clean team shutdown retains the previous manifest.
                        // If its exact carrier is gone, a new uncommitted pane
                        // cannot be that incumbent. Otherwise preserve the seat.
                        let old = seat.extra.get("legacy_row");
                        let expired = selected.state["status"] == "shutdown"
                            && row["station_instance_id"] == seat.instance_id
                            && seat.endpoint.as_ref().zip(old).is_some_and(|(ep, old)| {
                                ep["binding"] == seat.instance_id && ep["session_name"] == orphan.session.as_str()
                                    && ep["tmux_endpoint"].as_str().zip(transport.tmux_endpoint().as_deref())
                                        .is_some_and(|(a, b)| crate::topology::same_endpoint(a, b))
                                    && ep["pane_id"] == old["pane_id"] && ep["pane_pid"] == old["pane_pid"]
                                    && old["pane_birth_identity"].is_string() && ep["pane_birth_identity"] == old["pane_birth_identity"]
                                    && super::carrier::pane_pid(old).is_some_and(|pid| super::carrier::observe(old, pid).state.gone())
                            });
                        if !expired {
                            return Err(refused("station/aggregate conflict: a live pane remains; refusing orphan removal without verified seat identity"));
                        }
                    }
                    super::restart::require_safe_carrier_targets(
                        &selected.state,
                        &transport,
                        |pane| pane.pane_id == orphan.pane_id,
                    )?;
                    result["orphan_cleanup"] = json!({
                        "session":orphan.session.as_str(),
                        "window":orphan.window_name.as_ref().map(|window| window.as_str()),
                        "pane_id":orphan.pane_id.as_str(),
                    });
                    if dry_run {
                        result["status"] = json!("planned");
                        return Ok(result);
                    }
                    // start() re-resolves this admission under the seat lock.
                    transport.preserve_session_before_stop(
                        &orphan.session,
                        &[crate::transport::Target::Pane(orphan.pane_id.clone())],
                    ).map_err(|error| LifecycleError::Transport(error.to_string()))?;
                    crate::kill_audit::kill_seat_target(&selected.run_workspace, &transport,
                        "start_agent.orphan_stop", &crate::transport::Target::Pane(orphan.pane_id.clone()))
                        .map_err(|error| LifecycleError::Transport(error.to_string()))?;
                    crate::event_log::EventLog::new(&selected.run_workspace).write(
                        "start_agent.orphan_stop",
                        json!({"agent_id":request.agent.as_str(), "team_key":selected.team_key,
                            "session":orphan.session.as_str(),
                            "window":orphan.window_name.as_ref().map(|window| window.as_str()),
                            "pane_id":orphan.pane_id.as_str(), "outcome":"kill_acknowledged"}),
                    ).map_err(failed)?;
                }
            }
            // One fresh, bounded observation must find no live seat target.
            // This also retains the original refusal for every ineligible orphan.
            super::restart::ensure_agent_not_running(&selected.state, &request.agent, &transport)?;
        }
        result["status"] = json!(if dry_run { "planned" } else { "running" });
        if dry_run {
            return Ok(result);
        }
        crate::coordinator::retire_legacy_coordinator(&selected.run_workspace).map_err(failed)?;
        let started = start_existing(request, selected, &declaration, &transport)?;
        for (key, value) in started.as_object().into_iter().flatten() {
            result[key] = value.clone();
        }
        if started["startup_receipt"]["startup_blocked"] == true {
            mark_startup_blocked(&mut result);
        }
        if result["op"] == "resumed"
            && result["start_mode"]
                .as_str()
                .is_some_and(|mode| mode.starts_with("fresh"))
        {
            result["op"] = json!("fresh");
        }
        return Ok(result);
    }
    let description = describe_resolved(request, selected, false, &declaration)?;
    result["op"] = json!(description.op);
    result["declaration"] = description.declaration;
    result["status"] = json!(if dry_run { "planned" } else { "created" });
    if dry_run {
        return Ok(result);
    }
    if !selected.is_some_and(|selected| {
        super::launch::surface_has_runtime_team(&selected.state, &selected.team_key)
    }) {
        preflight_bootstrap(&declaration.text)?;
    }
    crate::coordinator::retire_legacy_coordinator(&request.workspace).map_err(failed)?;
    if let Some(selected) =
        selected.filter(|s| super::launch::surface_has_runtime_team(&s.state, &s.team_key))
    {
        let transport = super::restart::lifecycle_worker_tmux_backend_selection_for_state(
            &selected.run_workspace,
            &selected.state,
        )?
        .backend;
        let report = create_existing_team_seat(request, selected, &declaration, &transport)?;
        result["role_file"] = if crate::state::node_owner::caller().is_some() && request.role_file.is_some() {
            json!(managed_role(request))
        } else { json!(report.role_file) };
        result["start_mode"] = json!(report.start_mode);
        if report.startup_blocked {
            mark_startup_blocked(&mut result);
        }
    } else {
        bootstrap(request, &declaration, &mut result)?;
        if crate::state::node_owner::caller().is_some() && request.role_file.is_some() && result["ok"] == true {
            result["role_file"] = json!(managed_role(request));
        }
    }
    Ok(result)
}

fn mark_startup_blocked(result: &mut Value) {
    result["ok"] = json!(false);
    result["status"] = json!("partial");
    result["error"] = json!("non_composer: inspect the running Claude pane");
    result["readiness"] = json!({"ready":false,"state":"blocked","reason":"non_composer"});
}

struct StagedStartFile {
    path: PathBuf,
    prior: Option<Vec<u8>>,
    written: Option<Vec<u8>>,
    label: &'static str,
}

impl StagedStartFile {
    fn capture(path: &Path, label: &'static str) -> Result<Self, LifecycleError> {
        let prior = match std::fs::symlink_metadata(path) {
            Ok(_) => Some(std::fs::read(path).map_err(failed)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(failed(e)),
        };
        Ok(Self { path: path.to_path_buf(), prior, written: None, label })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), LifecycleError> {
        role_config::atomic_write(&self.path, bytes)?;
        self.written = Some(bytes.to_vec());
        Ok(())
    }
}

// Only explicit launch errors roll back staged declarations. Successful degraded
// or unverified receipts keep their existing semantics and no process is touched.
struct StartWriteSnapshot {
    role: StagedStartFile,
    agent_row: Option<Value>,
}

impl StartWriteSnapshot {
    fn capture(selected: &SelectedTeam, agent: &AgentId, role: &Path) -> Result<Self, LifecycleError> {
        Ok(Self {
            role: StagedStartFile::capture(role, "role file")?,
            agent_row: selected.state.get("agents").and_then(|rows| rows.get(agent.as_str())).cloned(),
        })
    }

    fn complete<T>(self, selected: &SelectedTeam, agent: &AgentId, spec: Option<StagedStartFile>, outcome: Result<T, LifecycleError>) -> Result<T, LifecycleError> {
        let error = match outcome {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let mut failures = Vec::new();
        for file in std::iter::once(self.role).chain(spec) {
            match role_config::restore_if_unchanged(&file.path, file.prior.as_deref(), file.written.as_deref()) {
                Ok(role_config::FileRestore::Unchanged | role_config::FileRestore::Restored) => {}
                Ok(role_config::FileRestore::Skipped) => failures.push(format!("rollback incomplete: {} changed concurrently; inspect before retrying", file.label)),
                Err(error) => failures.push(error.to_string()),
            }
        }
        // Commit only this seat against latest, with capture backfill disabled for
        // that seat, so archived/new capture fields cannot leak into the old row.
        let ids = [agent.as_str()];
        let restored = StateRepository::new(&selected.run_workspace).commit(
            StateWriteIntent::RestartTeam {
                team_key: &selected.team_key,
                topology_authority_agent_ids: &ids,
                skip_capture_backfill_agent_ids: &ids,
            },
            |state| {
                if !state.get("agents").is_some_and(Value::is_object) { state["agents"] = json!({}); }
                if let Some(rows) = state.get_mut("agents").and_then(Value::as_object_mut) {
                    match self.agent_row {
                        Some(row) => { rows.insert(agent.to_string(), row); }
                        None => { rows.remove(agent.as_str()); }
                    }
                }
            },
        );
        if let Err(error) = restored { failures.push(error.to_string()); }
        if !failures.is_empty() {
            return Err(LifecycleError::StatePersist(format!("{error}; {}", failures.join("; "))));
        }
        Err(error)
    }
}

fn create_existing_team_seat(
    request: &StartRequest,
    selected: &SelectedTeam,
    declaration: &Declaration,
    transport: &dyn crate::transport::Transport,
) -> Result<super::AddAgentReport, LifecycleError> {
    let mut snapshot = StartWriteSnapshot::capture(selected, &request.agent, &declaration.destination)?;
    snapshot.role.write(declaration.text.as_bytes())?;
    // The canonical resolver owns precedence. The inner reservation owns the
    // only spec write and rollback, including replacement of a declared row.
    let outcome = super::launch::add_agent_with_transport_at_paths_locked(
        &selected.run_workspace,
        &selected.team_dir,
        &request.agent,
        &declaration.destination,
        true,
        Some(&selected.team_key),
        transport,
        &declaration.compiled.agent,
    );
    snapshot.complete(selected, &request.agent, None, outcome)
}

fn start_existing(
    request: &StartRequest,
    selected: &SelectedTeam,
    declaration: &Declaration,
    transport: &dyn crate::transport::Transport,
) -> Result<Value, LifecycleError> {
    let mut spec = role_config::read_spec(selected)?;
    role_config::replace_spec_agent(&mut spec, &request.agent, &declaration.compiled.agent)?;
    crate::model::spec::validate_spec(&spec, &selected.run_workspace).map_err(rejected)?;
    #[cfg(unix)]
    if native(provider(&declaration.compiled.agent))
        && selected.state["agents"][request.agent.as_str()]["contract_instance"].is_null()
    {
        return start_unmaterialized_native(request, selected, declaration, &spec);
    }
    #[cfg(unix)]
    if native(provider(&declaration.compiled.agent)) {
        let config = crate::contract_runtime::config::read_start_declaration(
            &selected.run_workspace,
            &selected.team_dir,
            &selected.team_key,
            &declaration.destination,
            &declaration.text,
            request.agent.as_str(),
        )
        .map_err(rejected)?
        .ok_or_else(|| refused("native role is missing from its team declaration"))?;
        if request.session == SessionPolicy::Fresh {
            crate::contract_runtime::backend::preflight(&config).map_err(rejected)?;
        } else {
            let role = config
                .roles
                .iter()
                .find(|r| r.id.as_str() == request.agent.as_str())
                .ok_or_else(|| refused("native role not found"))?;
            if request.session == SessionPolicy::Preserve {
                let backend = crate::contract_runtime::backend::Backend::open_readonly(
                    &selected.run_workspace,
                    &selected.team_key,
                )
                .map_err(rejected)?;
                if backend.store.seat(&role.id).map_err(rejected)?.is_some() {
                    let resume = crate::contract_runtime::backend::prepare_resume(
                        &selected.run_workspace,
                        &selected.team_key,
                        &role.id,
                        Some(role),
                    )
                    .map_err(rejected)?;
                    if resume.native_launch()
                        != team_agent_contract::contract::types::Operation::Resume
                    {
                        return Err(refused(format!("session_preserve_unavailable: this provider requires a new native session; only with approval to start fresh run `{}`", fresh_command(request))));
                    }
                } else if selected.state["agents"][request.agent.as_str()]["contract_instance"]
                    .as_str()
                    .is_some()
                {
                    return Err(refused(format!("session_preserve_unavailable: the prior native identity is unavailable; only with approval to start fresh run `{}`", fresh_command(request))));
                }
            }
            if crate::contract_runtime::backend::preflight_start_role(
                &selected.run_workspace,
                &selected.team_key,
                role,
            )
            .map_err(rejected)?
            {
                crate::contract_runtime::backend::preflight(&config).map_err(rejected)?;
            }
        }
    }
    let continuation = continuation_admission(request, Some(selected), declaration)?;
    if let Some((row, super::StartMode::Resumed)) = &continuation {
        let mut applied = false;
        StateRepository::new(&selected.run_workspace)
            .commit(
                StateWriteIntent::StartAgent {
                    team_key: &selected.team_key,
                    agent_id: request.agent.as_str(),
                },
                |state| {
                    if let Some(current) = state
                        .get_mut("agents")
                        .and_then(|agents| agents.get_mut(request.agent.as_str()))
                    {
                        if crate::provider::session::capture::same_capture_incarnation(
                            current,
                            &selected.state["agents"][request.agent.as_str()],
                        ) {
                            crate::provider::session::capture::apply_capture_delta(current, row);
                            applied = true;
                        }
                    }
                },
            )
            .map_err(failed)?;
        if !applied {
            return Err(refused(
                "session incarnation changed during continuation admission",
            ));
        }
    }
    if request.session == SessionPolicy::Fresh
        || continuation.as_ref().is_some_and(|(_, mode)| {
            *mode == super::StartMode::Fresh
                && super::restart::has_prior_launch(
                    &selected.state["agents"][request.agent.as_str()],
                )
        })
    {
        #[cfg(unix)]
        if selected.state["agents"][request.agent.as_str()]["contract_instance"]
            .as_str()
            .is_some()
        {
            let id = team_agent_contract::contract::types::SeatId::new(request.agent.as_str())
                .map_err(failed)?;
            crate::contract_runtime::backend::retire(
                &selected.run_workspace,
                &selected.team_key,
                &id,
            )
            .map_err(failed)?;
        }
        archive_session(selected, &request.agent)?;
    }
    let spec_path =
        crate::model::paths::runtime_spec_path(&selected.run_workspace, &selected.team_key);
    let mut snapshot = StartWriteSnapshot::capture(selected, &request.agent, &declaration.destination)?;
    let mut spec_snapshot = StagedStartFile::capture(&spec_path, "runtime spec")?;
    snapshot.role.write(declaration.text.as_bytes())?;
    spec_snapshot.write(yaml::dumps(&spec).as_bytes())?;
    role_config::update_agent_config(
        selected,
        &request.agent,
        &declaration.compiled.agent,
        &declaration.destination,
    )?;
    #[cfg(unix)]
    if native(provider(&declaration.compiled.agent)) {
        let id = team_agent_contract::contract::types::SeatId::new(request.agent.as_str())
            .map_err(failed)?;
        let projection = snapshot.complete(selected, &request.agent, Some(spec_snapshot), crate::contract_runtime::framework::start_configured(
            &selected.run_workspace,
            &selected.team_dir,
            &selected.team_key,
            &id,
        )
        .map_err(failed))?;
        return Ok(
            json!({"status":"running","runtime":"contract","session_id":projection.get("session_id"),
            "generation":projection.get("generation"),"configuration_committed":true}),
        );
    }
    let outcome = snapshot.complete(selected, &request.agent, Some(spec_snapshot), super::restart::start_agent_at_paths_with_session(
        &selected.run_workspace,
        spec_path.parent().unwrap_or(&selected.team_dir),
        &request.agent,
        false,
        true,
        if continuation
            .as_ref()
            .is_some_and(|(_, mode)| *mode == super::StartMode::Fresh)
        {
            SessionPolicy::Fresh
        } else {
            request.session
        },
        Some(&selected.team_key),
        transport,
    ))?;
    Ok(match outcome {
        StartAgentOutcome::Running {
            start_mode,
            target,
            session_id,
            new_session_id,
            startup_receipt,
            ..
        } => json!({"status":"running","start_mode":start_mode,"target":target,
                "session_id":session_id.map(|s|s.to_string()),"new_session_id":new_session_id.map(|s|s.to_string()),
                "startup_receipt":startup_receipt,"configuration_committed":true}),
        StartAgentOutcome::Noop { target, .. } => {
            json!({"status":"already_running","target":target})
        }
    })
}

#[cfg(unix)]
fn native_continuation_admission(
    request: &StartRequest,
    selected: &SelectedTeam,
    role: &crate::contract_runtime::config::RoleConfig,
) -> Result<Option<team_agent_contract::contract::types::InstanceIdentity>, LifecycleError> {
    use team_agent_contract::{
        host::process::{sample_process, ProcessState},
        orchestration::store::SeatStatus,
    };
    let row = &selected.state["agents"][request.agent.as_str()];
    if crate::contract_runtime::backend::seat_authority_absent(
        &selected.run_workspace,
        &selected.team_key,
        &role.id,
    )
    .map_err(|error| rejected_native(error, selected, request.agent.as_str()))?
    {
        if request.session == SessionPolicy::Preserve
            && (row["native_recovery_archive"].is_string()
                || !super::restart::restart_agent_never_captured(row, None))
        {
            return Err(refused(format!("session_preserve_unavailable: prior launch context has no native continuation authority; only with approval to start fresh run `{}`", fresh_command(request))));
        }
        return Ok(None);
    }
    let backend = crate::contract_runtime::backend::Backend::open_readonly(
        &selected.run_workspace,
        &selected.team_key,
    )
    .map_err(rejected)?;
    let current = backend.store.seat(&role.id).map_err(rejected)?;
    if request.session == SessionPolicy::Fresh
        && current.is_some()
        && same_provider(
            row["provider"].as_str().unwrap_or(""),
            role.provider.as_str(),
        )
    {
        return Err(refused(format!("native identity needs reconciliation first; run `team-agent start {} --workspace {} --team {} --session preserve`, then stop it before requesting fresh",
            command_arg(request.agent.as_str()), command_arg(&selected.run_workspace.to_string_lossy()), command_arg(&selected.team_key))));
    }
    if request.session == SessionPolicy::Preserve {
        let current = current.as_ref().ok_or_else(|| refused(format!("session_preserve_unavailable: incomplete native startup has no verified continuation; only with approval to start fresh run `{}`", fresh_command(request))))?;
        if current.status != SeatStatus::Ready
            || !current.physical.as_ref().is_some_and(|target| {
                matches!(sample_process(&target.process), ProcessState::Alive)
            })
        {
            let resume = crate::contract_runtime::backend::prepare_resume(
                &selected.run_workspace,
                &selected.team_key,
                &role.id,
                Some(role),
            )
            .map_err(rejected)?;
            if resume.native_launch() != team_agent_contract::contract::types::Operation::Resume {
                return Err(refused(format!("session_preserve_unavailable: native continuation requires fresh; only with approval to start fresh run `{}`", fresh_command(request))));
            }
        }
    }
    Ok(current.map(|seat| seat.identity))
}

/// Keep legacy declarations and session history unchanged until the native
/// transaction commits. F0 owns peer conversion and restores it on compensation.
#[cfg(unix)]
fn start_unmaterialized_native(
    request: &StartRequest,
    selected: &SelectedTeam,
    declaration: &Declaration,
    spec: &Yaml,
) -> Result<Value, LifecycleError> {
    use team_agent_contract::orchestration::store::Outcome;
    let mut config = crate::contract_runtime::config::read_start_declaration(
        &selected.run_workspace,
        &selected.team_dir,
        &selected.team_key,
        &declaration.destination,
        &declaration.text,
        request.agent.as_str(),
    )
    .map_err(rejected)?
    .ok_or_else(|| refused("native role is missing"))?;
    crate::contract_runtime::framework::retain_registered_routes(&mut config, &selected.state);
    let role = config
        .roles
        .iter()
        .find(|role| role.id.as_str() == request.agent.as_str())
        .ok_or_else(|| refused("native role is missing"))?;
    let previous = native_continuation_admission(request, selected, role)?;
    let (_, record) = crate::contract_runtime::backend::start_with_peer_transfer(
        &selected.run_workspace,
        &selected.team_key,
        role,
        &config.members,
        true,
    )
    .map_err(failed)?;
    if record.outcome != Outcome::Committed {
        return Err(failed(format!("native startup operation={} phase={:?} outcome={:?}: {}; declaration and state unchanged",
            record.id.as_str(), record.phase, record.outcome, record.failure.as_deref().unwrap_or(""))));
    }
    let publication = (|| {
        role_config::atomic_write(&declaration.destination, declaration.text.as_bytes())?;
        role_config::atomic_write(
            &crate::model::paths::runtime_spec_path(&selected.run_workspace, &selected.team_key),
            yaml::dumps(spec).as_bytes(),
        )?;
        Ok::<(), LifecycleError>(())
    })();
    // Once committed, never report a rollback while a native process still owns
    // the seat. Publish its authority even if the editable declaration failed.
    let projected = crate::contract_runtime::commands::publish_at_with_change(
        &selected.run_workspace,
        &selected.team_key,
        &role.id,
        true,
        |state| {
            if request.session == SessionPolicy::Fresh {
                if let Some(row) = state["agents"][request.agent.as_str()].as_object_mut() {
                    archive_row(row);
                }
            }
            role_config::apply_agent_config(
                state,
                selected,
                &request.agent,
                &declaration.compiled.agent,
                &declaration.destination,
            );
        },
    );
    if let Err(error) = publication {
        return Err(failed(format!("native startup committed operation={} instance={}; declaration publication failed: {error}; projection={:?}",
            record.id.as_str(), record.target.identity.instance.as_str(), projected.as_ref().err())));
    }
    let projection = projected.map_err(|error| failed(format!(
        "native startup committed operation={} instance={}; state publication failed: {error}; retry the same start request to reconcile, do not remove the seat",
        record.id.as_str(), record.target.identity.instance.as_str(),
    )))?;
    let resumed =
        record.native_launch == Some(team_agent_contract::contract::types::Operation::Resume);
    let repaired = previous.as_ref() == Some(&record.target.identity);
    Ok(
        json!({"status":if repaired {"already_running"} else {"running"},"runtime":"contract","session_id":projection.get("session_id"),
        "generation":projection.get("generation"),"metadata_repaired":repaired,
        "start_mode":if repaired {"noop"} else if resumed {"resumed"} else {"fresh"},
        "operation_id":record.id.as_str(),"configuration_committed":true}),
    )
}

fn archive_session(selected: &SelectedTeam, agent: &AgentId) -> Result<(), LifecycleError> {
    // An intentional cleared tuple must not be filled back from the old disk row.
    StateRepository::new(&selected.run_workspace)
        .commit(
            StateWriteIntent::RestartTeam {
                team_key: &selected.team_key,
                topology_authority_agent_ids: &[agent.as_str()],
                skip_capture_backfill_agent_ids: &[agent.as_str()],
            },
            |state| {
                if let Some(row) = state["agents"][agent.as_str()].as_object_mut() {
                    archive_row(row);
                }
            },
        )
        .map_err(failed)?;
    Ok(())
}

fn archive_row(row: &mut serde_json::Map<String, Value>) {
    let mut previous = row.clone();
    previous.remove("session_history");
    let history = row.entry("session_history").or_insert_with(|| json!([]));
    if history.is_null() {
        *history = json!([]);
    }
    if let Some(history) = history.as_array_mut() {
        history.push(Value::Object(previous));
    }
    for key in [
        "session_id",
        "pending_session_id",
        "_pending_session_id",
        "pi_rpc",
        "pi_rpc_mode",
        "pi_editor_generation",
        "rollout_path",
        "captured_at",
        "captured_via",
        "capture_state",
        "claude_projects_root",
        "profile_launch",
        "managed_mcp_config",
        "spawn_cwd",
        "spawned_at",
        "spawn_epoch_ms",
        "last_result_at",
        "task_prompt_delivered",
        crate::lifecycle::launch::add_agent_state::FORK_PARENT_SESSION_ID,
        "attribution_confidence",
        "attribution_ambiguous",
        "contract_scope",
        "contract_instance",
        "contract_provider",
        "runtime_family",
        "generation",
        "native_endpoint",
        "native_pane",
        "pane_id",
        "pane_pid",
        "pane_birth_identity",
        "tmux_endpoint",
        "window",
    ] {
        row.remove(key);
    }
    row.insert("first_send_at".into(), Value::Null);
    row.insert("status".into(), json!("stopped"));
}

pub(crate) fn bootstrap_directory(request: &StartRequest) -> PathBuf {
    request
        .workspace
        .join(".team/start-source")
        .join(request.team.as_deref().unwrap_or("current"))
}

pub(crate) fn preflight_bootstrap(role: &str) -> Result<(), LifecycleError> {
    let (meta, _) = role_config::role_parts(role)?;
    let key = meta.get("provider").and_then(Yaml::as_str).unwrap_or("pi");
    if native(key) {
        return Ok(());
    }
    let provider =
        crate::provider::wire::parse_provider(key).ok_or_else(|| refused("unknown provider"))?;
    if !crate::provider::get_adapter(provider).is_installed() {
        return Err(refused(format!(
            "Provider {key} command '{}' not found on PATH",
            crate::provider::wire::command_name(provider)
        )));
    }
    if provider == crate::model::enums::Provider::Pi {
        let (_, catalog) =
            super::launch::pi_mcp::resolve_pi_executable_chain().map_err(rejected)?;
        if let Some(model) = meta.get("model").and_then(Yaml::as_str) {
            super::launch::pi_mcp::select_exact_pi_model(&catalog, model).map_err(rejected)?;
        }
    }
    Ok(())
}

/// Materialization has one owner. Failed admission removes only unchanged files
/// created by this attempt; partial/unknown runtime commits retain recovery input.
pub(crate) fn stage_sources<T>(
    workspace: &Path,
    directory: &Path,
    team: &str,
    agent: &str,
    role: &str,
    launch: impl FnOnce() -> Result<(bool, T), LifecycleError>,
) -> Result<T, LifecycleError> {
    use std::io::Write;
    let team_source = workspace.join("TEAM.md");
    let team_text = if team_source.is_file() {
        std::fs::read_to_string(team_source).map_err(failed)?
    } else {
        format!(
            "---\n{}---\n",
            yaml::dumps(&Yaml::Map(vec![("name".into(), Yaml::Str(team.into()))]))
        )
    };
    let role_dir = directory.join("agents");
    let absent: Vec<_> = [directory, role_dir.as_path()]
        .into_iter()
        .filter(|path| !path.exists())
        .collect();
    let mut created = Vec::new();
    let result = (|| {
        std::fs::create_dir_all(&role_dir).map_err(failed)?;
        for (path, text) in [
            (directory.join("TEAM.md"), team_text.as_str()),
            (role_dir.join(format!("{agent}.md")), role),
        ] {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    if let Err(error) = file
                        .write_all(text.as_bytes())
                        .and_then(|()| file.sync_all())
                    {
                        drop(file);
                        std::fs::remove_file(&path).map_err(failed)?;
                        return Err(failed(error));
                    }
                    created.push((path, text));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !std::fs::symlink_metadata(&path).map_err(failed)?.is_file()
                        || std::fs::read(&path).map_err(failed)? != text.as_bytes()
                    {
                        return Err(refused(format!(
                            "managed declaration differs: {}; existing input was preserved",
                            path.display()
                        )));
                    }
                }
                Err(error) => return Err(failed(error)),
            }
        }
        launch()
    })();
    let adopted = crate::state::persist::load_runtime_state_without_migrations(workspace)
        .map(|state| {
            let view = crate::state::projection::project_top_level_view(&state, team);
            let shared_source_adopted = view
                .get("team_dir")
                .and_then(Value::as_str)
                .and_then(|source| std::fs::canonicalize(source).ok())
                .zip(directory.canonicalize().ok())
                .is_some_and(|(source, directory)| source == directory)
                && view
                    .get("agents")
                    .and_then(Value::as_object)
                    .is_some_and(|agents| !agents.is_empty());
            !state.is_object()
                || shared_source_adopted
                || view
                    .get("agents")
                    .and_then(|agents| agents.get(agent))
                    .is_some()
        })
        .unwrap_or(true);
    if !result.as_ref().is_ok_and(|(ok, _)| *ok) && !adopted {
        for (path, text) in created.into_iter().rev() {
            if std::fs::read(&path).is_ok_and(|bytes| bytes == text.as_bytes()) {
                std::fs::remove_file(path).map_err(failed)?;
            }
        }
        for path in absent.into_iter().rev() {
            match std::fs::remove_dir(path) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => return Err(failed(error)),
            }
        }
    }
    result.map(|(_, result)| result)
}

fn bootstrap(
    request: &StartRequest,
    declaration: &Declaration,
    result: &mut Value,
) -> Result<(), LifecycleError> {
    let team = request.team.as_deref().unwrap_or("current");
    role_config::validate_id(&AgentId::new(team))?;
    let directory = bootstrap_directory(request);
    let staged = stage_sources(
        &request.workspace,
        &directory,
        team,
        request.agent.as_str(),
        &declaration.text,
        || {
            match super::quick_start_in_workspace_with_backend(
                &request.workspace,
                &directory,
                Some(team),
                true,
                Some(team),
                None,
            )? {
                QuickStartReport::Ready { session_name, .. } => {
                    result["session_name"] = json!(session_name.as_str());
                    result["readiness"] = json!({"ready":false,"state":"unverified"});
                }
                QuickStartReport::Partial { error, .. } => {
                    result["ok"] = json!(false);
                    result["status"] = json!("partial");
                    result["error"] = json!(error);
                }
                QuickStartReport::PreflightBlocked {
                    summary, blockers, next_actions, ..
                } => {
                    result["ok"] = json!(false);
                    result["status"] = json!("blocked");
                    result["error"] = json!(summary);
                    result["blockers"] = json!(blockers);
                    result["next_actions"] = json!(next_actions);
                    result["effects"] = json!({
                        "coordinator_start": "not_attempted",
                        "worker_panes_started": [],
                    });
                }
                QuickStartReport::ExistingRuntime { .. } => return Err(refused(
                    "team context appeared during bootstrap; inspect status before retrying start",
                )),
            }
            Ok((result["ok"] == true, result.clone()))
        },
    )?;
    *result = staged;
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "../../tests/support/proc_guard.rs"]
mod carrier_fixture;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn archival_retains_the_previous_tuple_when_legacy_history_was_null() {
        let mut row = json!({"provider":"pi","session_id":"previous","rollout_path":"/old",
            "session_history":null,"explicit_stop":true})
        .as_object()
        .unwrap()
        .clone();
        archive_row(&mut row);
        assert_eq!(row["session_history"][0]["session_id"], "previous");
        assert_eq!(row["session_history"][0]["rollout_path"], "/old");
        assert!(!row.contains_key("session_id"));
        assert_eq!(row["explicit_stop"], true);
        row.insert("provider".into(), json!("cursor"));
        row.insert("session_id".into(), json!("native"));
        assert_eq!(row["session_history"][0]["provider"], "pi");
        assert_eq!(row["session_id"], "native");
    }

    #[test]
    fn fresh_archive_does_not_backfill_the_previous_capture_or_touch_siblings() {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        let captured = json!({"provider":"pi", "status":"stopped", "explicit_stop":true,
            "session_id":"previous", "rollout_path":"old.jsonl", "captured_at":"2026-01-01T00:00:00Z",
            "captured_via":"file", "capture_state":"captured", "claude_projects_root":"old-pi-root",
            "spawn_cwd":"old-cwd", "spawned_at":"2026-01-01T00:00:00Z", "task_prompt_delivered":true});
        let state = json!({"active_team_key":"current", "team_key":"current", "session_name":"team-current",
            "agents":{"reviewer":captured.clone(), "sibling":{"provider":"fake","status":"stopped"}}});
        let path = crate::state::persist::runtime_state_path(temp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        let selected = SelectedTeam {
            run_workspace: temp.path().into(),
            team_key: "current".into(),
            team_dir: temp.path().into(),
            spec_workspace: None,
            spec_path: None,
            state: state.clone(),
        };
        archive_session(&selected, &AgentId::new("reviewer")).unwrap();
        let (after, refusal) = crate::state::projection::resolve_team_scoped_state(
            temp.path(), Some("current"),
        ).unwrap();
        assert!(refusal.is_none());
        let after = after.unwrap();
        let row = &after["agents"]["reviewer"];
        // Loading normalizes absent session fields to null; compare everything else exactly.
        let non_null = |value: &Value| {
            let mut value = value.clone();
            value.as_object_mut().unwrap().retain(|_, field| !field.is_null());
            value
        };
        assert_eq!(non_null(&row["session_history"][0]), captured);
        for key in [
            "session_id",
            "rollout_path",
            "capture_state",
            "claude_projects_root",
            "spawn_cwd",
            "spawned_at",
            "task_prompt_delivered",
        ] {
            assert!(
                row.get(key).is_none_or(Value::is_null),
                "{key} must not leak into the new incarnation: {row}"
            );
        }
        assert_eq!(non_null(&after["agents"]["sibling"]), state["agents"]["sibling"]);
        assert_eq!(row["explicit_stop"], true);
    }

    fn request(workspace: &Path) -> StartRequest {
        StartRequest {
            workspace: workspace.into(),
            team: None,
            agent: AgentId::new("reviewer"),
            role_file: None,
            patch: RoleConfigPatch::default(),
            session: SessionPolicy::Preserve,
        }
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial(env)]
    fn stopped_carrier_birth_is_null_and_live_carrier_is_fenced() {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        let id = AgentId::new("reviewer");
        let mut selected = SelectedTeam {
            run_workspace: temp.path().into(),
            team_key: "current".into(),
            team_dir: temp.path().into(),
            spec_workspace: None,
            spec_path: None,
            state: json!({"agents":{"reviewer":{"status":"stopped"}}}),
        };
        assert_eq!(carrier_birth(&selected, &id).unwrap(), Value::Null);
        // c8639440: record real owned carriers while alive, then prove the gone/live boundary.
        use std::io::Write;
        let mut child = carrier_fixture::FixtureGroup::presence(temp.path(), std::time::Duration::from_secs(30));
        super::super::carrier::record(selected.state["agents"]["reviewer"].as_object_mut().unwrap(), Some(child.id()));
        child.stdin.as_mut().unwrap().write_all(b"exit\n").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(carrier_birth(&selected, &id).unwrap(), Value::Null);
        let live = carrier_fixture::FixtureGroup::presence(temp.path(), std::time::Duration::from_secs(30));
        super::super::carrier::record(selected.state["agents"]["reviewer"].as_object_mut().unwrap(), Some(live.id()));
        assert!(!carrier_birth(&selected, &id).unwrap().is_null());
    }

    fn a16_fixture(existing: bool) -> (crate::lifecycle::tests::TestWorkspace, SelectedTeam, String) {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("agents")).unwrap();
        std::fs::write(root.join("TEAM.md"), "---\nname: current\nprovider: fake\n---\nTeam\n").unwrap();
        for id in ["seed", "new"] {
            std::fs::write(root.join(format!("agents/{id}.md")),
                format!("---\nname: {id}\nprovider: fake\nmodel: fake\n---\nRole\n")).unwrap();
        }
        let spec_path = crate::model::paths::runtime_spec_path(&root, "current");
        // Deliberate extra whitespace proves restoration does not reserialize YAML.
        let before_spec = format!("{}\n", yaml::dumps(&crate::compiler::compile_team(&root).unwrap()));
        std::fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
        std::fs::write(&spec_path, &before_spec).unwrap();
        if !existing { std::fs::remove_file(root.join("agents/new.md")).unwrap(); }
        let mut team = json!({"team_key":"current","team_name":"current","workspace":root,"team_dir":root,
            "session_name":"a16-current","agents":{"seed":{"provider":"fake","status":"stopped","marker":"keep"}}});
        if existing { team["agents"]["new"] = json!({"provider":"fake","model":"fake","status":"stopped"}); }
        let mut state = team.clone();
        state["teams"] = json!({"current":team});
        StateRepository::new(&root).save(StateWriteIntent::LaunchTeam, &state).unwrap();
        let selected = SelectedTeam {
            run_workspace: root.clone(), team_key: "current".into(), team_dir: root,
            spec_workspace: None, spec_path: Some(spec_path), state: team,
        };
        (temp, selected, before_spec)
    }

    #[test]
    #[serial_test::serial(env)]
    fn a16_creation_launch_error_removes_new_role_and_restores_spec_and_row() {
        use crate::transport::test_support::OfflineTransport;
        let (_temp, selected, before_spec) = a16_fixture(false);
        assert!(super::super::launch::surface_has_runtime_team(&selected.state, "current"));
        let mut request = request(&selected.run_workspace);
        request.agent = AgentId::new("new");
        request.patch.provider = Some("fake".into());
        request.patch.model = Some("replacement".into());
        let declaration = resolve(&request, Some(&selected)).unwrap();
        let role = selected.team_dir.join("agents/new.md");
        assert_eq!(declaration.destination, role);
        assert!(!role.exists());
        let _lock = super::super::lock::acquire_seat_lifecycle_lock(
            super::super::lock::LifecycleLockRequest { workspace: &selected.run_workspace,
                operation: "start", team: Some("current"), agent_id: Some(&request.agent) }
        ).unwrap();
        let transport = OfflineTransport::new().with_spawn_failure("new", "a16 launch failure");
        // This is an explicit launch error, not a degraded success.
        assert!(create_existing_team_seat(&request, &selected, &declaration, &transport).is_err());
        assert!(!role.exists(), "failed creation left its generated role behind");
        assert_eq!(std::fs::read_to_string(selected.spec_path.as_ref().unwrap()).unwrap(), before_spec);
        let after = StateRepository::new(&selected.run_workspace).load_workspace_if_exists_without_migrations().unwrap().unwrap();
        assert!(after["teams"]["current"]["agents"].get("new").is_none());
        assert_eq!(after["teams"]["current"]["agents"]["seed"], selected.state["agents"]["seed"]);
    }

    #[test]
    #[serial_test::serial(env)]
    fn a16_both_rollback_owners_preserve_concurrent_files_and_exact_uncontended_bytes() {
        use super::super::launch::{prepare_reserved_spec, rollback_add_agent_atomic,
            with_spec_rollback_warning, write_spec_atomic};
        for existing in [true, false] {
            for (fail_launch, spec_conflict, role_conflict) in [
                (true, false, false), (true, true, false), (true, false, true), (false, false, false)
            ] {
                let (_temp, selected, before_spec) = a16_fixture(existing);
                let mut request = request(&selected.run_workspace);
                request.agent = AgentId::new("new");
                request.patch.provider = Some("fake".into());
                request.patch.model = Some("replacement".into());
                let declaration = resolve(&request, Some(&selected)).unwrap();
                let role = &declaration.destination;
                let before_role = std::fs::read(role).ok();
                let spec_path = selected.spec_path.as_ref().unwrap();
                let _lock = super::super::lock::acquire_seat_lifecycle_lock(
                    super::super::lock::LifecycleLockRequest { workspace: &selected.run_workspace,
                        operation: "start", team: Some("current"), agent_id: Some(&request.agent) }
                ).unwrap();
                let mut snapshot = StartWriteSnapshot::capture(&selected, &request.agent, role).unwrap();
                snapshot.role.write(declaration.text.as_bytes()).unwrap();
                let mut spec = role_config::read_spec(&selected).unwrap();
                if existing {
                    role_config::replace_spec_agent(&mut spec, &request.agent, &declaration.compiled.agent).unwrap();
                    crate::model::spec::validate_spec(&spec, &selected.run_workspace).unwrap();
                } else {
                    prepare_reserved_spec(&mut spec, &request.agent, declaration.compiled.agent.clone(),
                        Some(&declaration.compiled.agent), &selected.run_workspace).unwrap();
                }
                let count = |spec: &Yaml| spec.get("agents").and_then(Yaml::as_list).unwrap().iter()
                    .filter(|row| row.get("id").and_then(Yaml::as_str) == Some("new")).count();
                assert_eq!(count(&spec), 1, "successful reservation must have exactly one id");
                let written_spec = yaml::dumps(&spec);
                let spec_snapshot = if existing {
                    let mut file = StagedStartFile::capture(spec_path, "runtime spec").unwrap();
                    file.write(written_spec.as_bytes()).unwrap();
                    Some(file)
                } else {
                    write_spec_atomic(spec_path, &spec).unwrap();
                    None // The creation leaf must never restore the spec a second time.
                };
                let repo = StateRepository::new(&selected.run_workspace);
                repo.commit(StateWriteIntent::StartAgent { team_key: "current", agent_id: "new" },
                    |state| state["agents"]["new"] = json!({"provider":"fake","status":"starting",
                        "session_id":"00000000-0000-4000-8000-000000000016"})).unwrap();
                let concurrent_spec = format!("{written_spec}\n# concurrent seat owns these bytes\n");
                let concurrent_role = b"concurrent role writer\n";
                if spec_conflict { std::fs::write(spec_path, &concurrent_spec).unwrap(); }
                if role_conflict { std::fs::write(role, concurrent_role).unwrap(); }
                let result = if fail_launch {
                    let error = refused("a16 injected launch failure");
                    let error = if existing { error } else {
                        let skipped = rollback_add_agent_atomic(&selected.run_workspace, spec_path,
                            Some(&before_spec), Some(&written_spec), None, Some("current"),
                            &request.agent, "a16_injected_launch_failure");
                        assert_eq!(skipped, spec_conflict);
                        with_spec_rollback_warning(error, skipped)
                    };
                    snapshot.complete::<()>(&selected, &request.agent, spec_snapshot, Err(error))
                } else {
                    snapshot.complete(&selected, &request.agent, spec_snapshot, Ok(()))
                };
                if !fail_launch {
                    result.unwrap();
                    assert_eq!(std::fs::read(role).unwrap(), declaration.text.as_bytes());
                    assert_eq!(std::fs::read_to_string(spec_path).unwrap(), written_spec);
                    assert_eq!(count(&role_config::read_spec(&selected).unwrap()), 1);
                    continue;
                }
                let message = result.unwrap_err().to_string();
                assert!(message.contains("a16 injected launch failure"));
                assert_eq!(message.contains("rollback incomplete: runtime spec changed concurrently; inspect before retrying"), spec_conflict);
                assert_eq!(message.contains("rollback incomplete: role file changed concurrently; inspect before retrying"), role_conflict);
                assert_eq!(std::fs::read_to_string(spec_path).unwrap(), if spec_conflict { concurrent_spec } else { before_spec });
                assert_eq!(std::fs::read(role).ok(), if role_conflict { Some(concurrent_role.to_vec()) } else { before_role });
                let after = repo.load_workspace_if_exists_without_migrations().unwrap().unwrap();
                assert_eq!(after["teams"]["current"]["agents"].get("new"), selected.state["agents"].get("new"));
                assert_eq!(after["teams"]["current"]["agents"]["seed"], selected.state["agents"]["seed"]);
            }
        }
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial(env)]
    fn a15_stopped_symlink_role_model_change_is_refused_before_spawn() {
        use std::os::unix::fs::{symlink, MetadataExt};
        use crate::transport::test_support::OfflineTransport;
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("agents")).unwrap();
        std::fs::write(root.join("TEAM.md"), "---\nname: current\nprovider: fake\n---\nTeam\n").unwrap();
        let original = b"---\nname: w6\nprovider: fake\nmodel: fake\n---\nRole\n";
        let master = root.join("master.md");
        let link = root.join("agents/w6.md");
        std::fs::write(&master, original).unwrap();
        symlink(&master, &link).unwrap();
        let inode = std::fs::symlink_metadata(&link).unwrap().ino();
        let spec_path = root.join("team.spec.yaml");
        let spec_bytes = yaml::dumps(&crate::compiler::compile_team(&root).unwrap());
        std::fs::write(&spec_path, &spec_bytes).unwrap();
        let selected = SelectedTeam {
            run_workspace: root.clone(), team_key: "current".into(), team_dir: root.clone(),
            spec_workspace: None, spec_path: Some(spec_path.clone()),
            state: json!({"agents":{"w6":{"provider":"fake","status":"stopped"}}}),
        };
        let mut request = request(&root);
        request.agent = AgentId::new("w6");
        request.patch.model = Some("replacement".into());
        let declaration = resolve(&request, Some(&selected)).unwrap();
        assert_eq!(declaration.destination, link);
        assert_ne!(declaration.text.as_bytes(), original);
        // Exercise the real stopped-seat override write path without an OS carrier.
        let transport = OfflineTransport::new();
        let error = start_existing(&request, &selected, &declaration, &transport).unwrap_err();
        assert!(error.to_string().contains("refusing to replace symlink"), "{error}");
        let metadata = std::fs::symlink_metadata(&link).unwrap();
        assert!(metadata.file_type().is_symlink());
        assert_eq!(metadata.ino(), inode);
        assert_eq!(std::fs::read_link(&link).unwrap(), master);
        assert_eq!(std::fs::read(&master).unwrap(), original);
        assert_eq!(std::fs::read_to_string(spec_path).unwrap(), spec_bytes);
        assert!(transport.calls().is_empty(), "{:?}", transport.calls());
    }

    #[test]
    fn admission_failure_is_a_refusal_not_a_persistence_failure() {
        assert!(matches!(
            rejected("native admission failed"),
            LifecycleError::RequirementUnmet(_)
        ));
    }

    #[test]
    #[serial_test::serial(env)]
    fn empty_workspace_resolution_is_pure_and_reports_safe_defaults() {
        let _env = crate::hermetic::HermeticTestEnv::enter("seat-defaults");
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        let request = request(temp.path());
        let description = describe(&request, None, false).unwrap();
        assert_eq!(description.op, "created");
        assert_eq!(description.declaration["provider"], "pi");
        assert_eq!(description.declaration["bypass"], false);
        assert!(description
            .defaulted
            .as_array()
            .unwrap()
            .contains(&json!("provider")));
        assert!(description
            .defaulted
            .as_array()
            .unwrap()
            .contains(&json!("model")));
        assert!(std::fs::read_dir(temp.path()).unwrap().next().is_none());
    }

    #[test]
    fn explicit_declaration_has_no_defaulted_launch_decisions() {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        let mut request = request(temp.path());
        request.patch.provider = Some("pi".into());
        request.patch.model = Some("openai-codex/gpt-6-luna".into());
        request.patch.effort = Some("high".into());
        request.patch.bypass = Some(false);
        let description = describe(&request, None, false).unwrap();
        assert_eq!(description.defaulted, json!([]));
        assert_eq!(description.declaration["model"], "openai-codex/gpt-6-luna");
    }

    #[test]
    fn nonresumable_legacy_seat_reports_fresh_even_with_context_markers() {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        std::fs::create_dir(temp.path().join("agents")).unwrap();
        std::fs::write(
            temp.path().join("agents/reviewer.md"),
            "---\nprovider: fake\n---\nReview.\n",
        )
        .unwrap();
        let mut request = request(temp.path());
        request.patch.provider = Some("fake".into());
        let selected = SelectedTeam {
            run_workspace: temp.path().into(),
            team_key: "current".into(),
            team_dir: temp.path().into(),
            spec_workspace: None,
            spec_path: None,
            state: json!({"agents":{"reviewer":{"provider":"fake","status":"stopped",
                "session_id":"not-resumable","first_send_at":"2026-01-01T00:00:00Z"}}}),
        };
        let before = selected.state.clone();
        let declaration = resolve(&request, Some(&selected)).unwrap();
        let (_, mode) = continuation_admission(&request, Some(&selected), &declaration)
            .unwrap()
            .unwrap();
        assert_eq!(mode, crate::lifecycle::StartMode::Fresh);
        assert_eq!(
            describe_resolved(&request, Some(&selected), false, &declaration)
                .unwrap()
                .op,
            "fresh"
        );
        assert_eq!(selected.state, before);
        let mut invalid = selected;
        invalid.state["agents"]["reviewer"]["task_prompt_delivered"] = json!("unknown");
        assert!(continuation_admission(&request, Some(&invalid), &declaration).is_err());
        let entries = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
        assert_eq!(
            (entries(temp.path()), entries(&temp.path().join("agents"))),
            (1, 1),
            "planning writes nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unmaterialized_native_seat_reports_fresh_without_reserving_authority() {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        std::fs::create_dir(temp.path().join("agents")).unwrap();
        std::fs::write(
            temp.path().join("agents/reviewer.md"),
            "---\nprovider: cursor\nmodel: composer-2.5\n---\nReview.\n",
        )
        .unwrap();
        let mut request = request(temp.path());
        request.patch.provider = Some("cursor".into());
        request.patch.model = Some("composer-2.5".into());
        let selected = SelectedTeam {
            run_workspace: temp.path().into(),
            team_key: "current".into(),
            team_dir: temp.path().into(),
            spec_workspace: None,
            spec_path: None,
            state: json!({"agents":{"reviewer":{"provider":"cursor","status":"stopped","explicit_stop":true}}}),
        };
        // Host-independent: native CLI preflight is not part of the receipt decision.
        let declaration = resolve(&request, Some(&selected)).unwrap();
        assert_eq!(
            describe_resolved(&request, Some(&selected), false, &declaration)
                .unwrap()
                .op,
            "fresh"
        );
        let entries = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
        assert_eq!(
            (entries(temp.path()), entries(&temp.path().join("agents"))),
            (1, 1),
            "planning writes nothing"
        );
    }

    #[test]
    fn adoption_overlays_explicit_fields_without_mutating_the_source() {
        let temp = crate::lifecycle::tests::TestWorkspace::new();
        std::fs::create_dir(temp.path().join("agents")).unwrap();
        let source = temp.path().join("agents/reviewer.md");
        let original = "---\nprovider: pi\ndangerously_skip_permissions: true\n---\nReview.\n";
        std::fs::write(&source, original).unwrap();
        let mut request = request(temp.path());
        request.patch.bypass = Some(false);
        let description = describe(&request, None, false).unwrap();
        assert_eq!(description.op, "adopted");
        assert_eq!(description.declaration["bypass"], false);
        assert!(!description
            .defaulted
            .as_array()
            .unwrap()
            .contains(&json!("bypass")));
        assert_eq!(std::fs::read_to_string(source).unwrap(), original);
    }
}
