use super::errors::error_value;
use super::restart_receipt::append_restart_binding_guidance;
use super::restart_value;
use std::path::Path;
use crate::cli::types::CliError;
use serde_json::{Value, json};

///
/// `runtime.restart`(`cmd_restart`)。
pub fn restart(
    workspace: &Path,
    allow_fresh: bool,
    team: Option<&str>,
    session_converge_deadline_ms: Option<u64>,
) -> Result<Value, CliError> {
    #[cfg(unix)]
    if let Some(receipt) = crate::contract_runtime::commands::restart(workspace, team, allow_fresh)? {
        return Ok(receipt);
    }
    match crate::lifecycle::restart_with_session_convergence_deadline(
        workspace,
        allow_fresh,
        team,
        session_converge_deadline_ms,
    ) {
        Ok(report) => {
            let mut value = restart_value(report, team);
            append_restart_binding_guidance(&mut value, workspace, team);
            Ok(value)
        },
        Err(e) => Ok(error_value(e)),
    }
}
///
/// `runtime.stop_agent`(`cmd_stop_agent`)。
pub fn stop_agent(
    workspace: &Path,
    agent: &str,
    team: Option<&str>,
) -> Result<Value, CliError> {
    #[cfg(unix)]
    if let Some(receipt) = crate::contract_runtime::commands::stop_agent(workspace, team, agent)? {
        return Ok(receipt);
    }
    let agent_id = crate::model::ids::AgentId::new(agent);
    #[cfg(unix)]
    crate::contract_runtime::framework::require_legacy_lifecycle(
        workspace, team, Some(agent), "stop-agent",
    )?;
    match crate::lifecycle::stop_agent(workspace, &agent_id, team) {
        Ok(report) => Ok(json!({"ok": true, "agent_id": agent, "stopped": report.stopped})),
        Err(e) => Ok(error_value(e)),
    }
}
///
/// `runtime.reset_agent`(`cmd_reset_agent`;`--discard-session` 必需)。
pub fn reset_agent(
    workspace: &Path,
    agent: &str,
    discard_session: bool,
    team: Option<&str>,
) -> Result<Value, CliError> {
    #[cfg(unix)]
    if let Some(receipt) =
        crate::contract_runtime::commands::reset_agent(workspace, team, agent, discard_session)?
    {
        return Ok(receipt);
    }
    let agent_id = crate::model::ids::AgentId::new(agent);
    #[cfg(unix)]
    crate::contract_runtime::framework::require_legacy_lifecycle(
        workspace,
        team,
        Some(agent),
        "reset-agent",
    )?;
    match crate::lifecycle::reset_agent(workspace, &agent_id, discard_session, true, team) {
        Ok(crate::lifecycle::ResetAgentOutcome::Reset {
            env,
            start_mode,
            discarded_session_id,
            session_id,
            new_session_id,
            capture_state,
            reset_proof,
            weak_reset_warning,
        }) => Ok(json!({
            "ok": true,
            "agent_id": env.agent_id.as_str(),
            "status": "reset",
            "state_file": env.state_file.to_string_lossy().to_string(),
            "coordinator_started": env.coordinator_started,
            "start_mode": start_mode,
            "discarded_session_id": discarded_session_id.as_ref().map(|id| id.as_str()),
            "session_id": session_id.as_ref().map(|id| id.as_str()),
            "new_session_id": new_session_id.as_ref().map(|id| id.as_str()),
            "capture_state": capture_state,
            "reset_proof": reset_proof,
            "weak_reset_warning": weak_reset_warning,
        })),
        Ok(crate::lifecycle::ResetAgentOutcome::Refused { reason }) => Ok(json!({
            "ok": false,
            "agent_id": agent,
            "status": "refused",
            "reason": match reason {
                crate::lifecycle::ResetRefusal::DiscardSessionRequired => "discard_session_required",
            },
        })),
        Err(e) => Ok(error_value(e)),
    }
}
///
/// `runtime.fork_agent`(`cmd_fork_agent`;`--as` 必需)。
pub fn fork_agent(
    workspace: &Path,
    source_agent: &str,
    as_agent_id: &str,
    label: Option<&str>,
    team: Option<&str>,
) -> Result<Value, CliError> {
    let source = crate::model::ids::AgentId::new(source_agent);
    let dest = crate::model::ids::AgentId::new(as_agent_id);
    // A contract seat forks through the generic contract pipeline; every
    // leaf's descriptor decides admission. No legacy fallback is taken.
    #[cfg(unix)]
    if let Some(receipt) =
        crate::contract_runtime::fork::fork_agent(workspace, team, source_agent, as_agent_id, label)?
    {
        return Ok(receipt);
    }
    #[cfg(unix)]
    crate::contract_runtime::framework::require_legacy_lifecycle(
        workspace,
        team,
        Some(source_agent),
        "fork-agent",
    )?;
    match crate::lifecycle::fork_agent(workspace, &source, &dest, label, true, team) {
        Ok(report) => {
            let mut value = json!({
                "ok": true,
                "source_agent_id": report.source_agent_id.as_str(),
                "new_agent_id": report.new_agent_id.as_str(),
                "session_id": report.session_id.as_ref().map(|session| session.as_str()),
                "new_session_id": report.session_id.as_ref().map(|session| session.as_str()),
                "backing_state": report.backing_state,
            });
            if let (Some(details), Some(object)) = (report.pi_fork, value.as_object_mut()) {
                object.insert("status".to_string(), json!("forked"));
                object.insert("target".to_string(), json!(report.new_agent_id.as_str()));
                object.insert(
                    "source_session_id".to_string(),
                    json!(details.source_session_id.as_str()),
                );
                object.insert("session_id".to_string(), json!(details.session_id.as_str()));
                object.insert(
                    "backing_path".to_string(),
                    json!(details.backing_path.0.to_string_lossy().to_string()),
                );
            }
            Ok(value)
        }
        Err(e) => Ok(error_value(e)),
    }
}
pub fn clone_agent(
    workspace: &Path,
    source_agent: &str,
    as_agent_id: &str,
    label: Option<&str>,
    team: Option<&str>,
) -> Result<Value, CliError> {
    let source = crate::model::ids::AgentId::new(source_agent);
    let dest = crate::model::ids::AgentId::new(as_agent_id);
    #[cfg(unix)]
    crate::contract_runtime::framework::require_legacy_lifecycle(
        workspace,
        team,
        Some(source_agent),
        "clone-agent",
    )?;
    match crate::lifecycle::clone_agent(workspace, &source, &dest, label, true, team) {
        Ok(report) => Ok(json!({
            "ok": true,
            "status": "cloned",
            "source_agent_id": report.source_agent_id.as_str(),
            "new_agent_id": report.new_agent_id.as_str(),
            "session_id": report.session_id.as_ref().map(|session| session.as_str()),
            "new_session_id": report.session_id.as_ref().map(|session| session.as_str()),
            "backing_path": report.backing_path.as_ref().map(|path| path.to_string_lossy()),
            "backing_state": report.backing_state,
        })),
        Err(error) => Ok(error_value(error)),
    }
}
///
/// `runtime.remove_agent`(`cmd_remove_agent`;`--from-spec` 须配 `--confirm`)。
pub fn remove_agent(
    workspace: &Path,
    agent: &str,
    from_spec: bool,
    confirm: bool,
    force: bool,
    team: Option<&str>,
) -> Result<Value, CliError> {
    #[cfg(unix)]
    if let Some(receipt) = crate::contract_runtime::commands::remove_agent(
        workspace, team, agent, from_spec, confirm, force,
    )? {
        return Ok(receipt);
    }
    let agent_id = crate::model::ids::AgentId::new(agent);
    #[cfg(unix)]
    crate::contract_runtime::framework::require_legacy_lifecycle(
        workspace,
        team,
        Some(agent),
        "remove-agent",
    )?;
    match crate::lifecycle::remove_agent_flag_requirements(workspace, &agent_id, team) {
        Ok(requirements) => {
            if !remove_agent_missing_flags(from_spec, confirm, force, &requirements).is_empty()
            {
                return Ok(remove_agent_flag_refusal(
                    workspace,
                    agent,
                    team,
                    from_spec,
                    confirm,
                    force,
                    &requirements,
                ));
            }
        }
        Err(error) if confirm && !force => return Ok(error_value(error)),
        Err(_) => {}
    }
    if !confirm {
        return Ok(
            json!({"ok": false, "agent_id": agent, "error": "remove-agent requires --confirm"}),
        );
    }
    match crate::lifecycle::remove_agent(workspace, &agent_id, from_spec, force, team) {
        Ok(report @ crate::lifecycle::RemoveAgentOutcome::Removed { .. }) => Ok(json!({
            "ok": true,
            "agent_id": agent,
            "status": "removed",
            "report": format!("{report:?}"),
        })),
        Ok(crate::lifecycle::RemoveAgentOutcome::RefusedFromSpecConfirm { .. }) => Ok(json!({
            "ok": false,
            "agent_id": agent,
            "status": "refused",
            "reason": "from_spec_confirm_required",
            "error": "remove-agent requires --from-spec --confirm for spec-defined agents",
            "action": "rerun with --from-spec --confirm, or omit --from-spec only for dynamic agents",
        })),
        Ok(crate::lifecycle::RemoveAgentOutcome::RefusedForceRequired { .. }) => Ok(json!({
            "ok": false,
            "agent_id": agent,
            "status": "refused",
            "reason": "force_required",
            "error": "agent is running; remove-agent requires --force",
            "action": "rerun with --force to stop and remove the running agent",
        })),
        Ok(crate::lifecycle::RemoveAgentOutcome::RefusedRequiredFlags { .. }) => Ok(json!({
            "ok": false,
            "agent_id": agent,
            "status": "refused",
            "reason": "remove_agent_flags_required",
            "error": "remove-agent required flags changed; rerun the command from the latest refusal",
        })),
        Err(e) => Ok(error_value(e)),
    }
}

fn remove_agent_flag_refusal(
    workspace: &Path,
    agent: &str,
    team: Option<&str>,
    from_spec: bool,
    confirm: bool,
    force: bool,
    requirements: &crate::lifecycle::RemoveAgentFlagRequirements,
) -> Value {
    let required_flags = remove_agent_required_flags(requirements);
    let missing_flags = remove_agent_missing_flags(from_spec, confirm, force, requirements);
    let reason = if missing_flags.len() == 1 {
        match missing_flags[0] {
            "--confirm" => "confirm_required",
            "--from-spec" => "from_spec_confirm_required",
            "--force" => "force_required",
            _ => "remove_agent_flags_required",
        }
    } else {
        "remove_agent_flags_required"
    };
    let command = remove_agent_command(workspace, agent, team, &required_flags);
    let required = required_flags.join(" ");
    json!({
        "ok": false,
        "agent_id": agent,
        "status": "refused",
        "reason": reason,
        "error": format!("remove-agent requires {required} for this agent"),
        "action": format!("rerun: {command}"),
        "command": command,
        "missing_flags": missing_flags,
        "required_flags": required_flags,
        "state": {
            "from_spec_required": requirements.from_spec_required,
            "running": requirements.force_required,
            "has_session": requirements.has_session,
        },
    })
}

fn remove_agent_missing_flags(
    from_spec: bool,
    confirm: bool,
    force: bool,
    requirements: &crate::lifecycle::RemoveAgentFlagRequirements,
) -> Vec<&'static str> {
    remove_agent_required_flags(requirements)
        .into_iter()
        .filter(|flag| match *flag {
            "--from-spec" => !from_spec,
            "--confirm" => !confirm,
            "--force" => !force,
            _ => false,
        })
        .collect()
}

fn remove_agent_required_flags(
    requirements: &crate::lifecycle::RemoveAgentFlagRequirements,
) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if requirements.from_spec_required {
        flags.push("--from-spec");
    }
    flags.push("--confirm");
    if requirements.force_required {
        flags.push("--force");
    }
    flags
}

fn remove_agent_command(
    workspace: &Path,
    agent: &str,
    team: Option<&str>,
    required_flags: &[&str],
) -> String {
    let mut parts = vec![
        "team-agent".to_string(),
        "agent".to_string(),
        "remove".to_string(),
        shell_arg(agent),
        "--workspace".to_string(),
        shell_arg(&workspace.to_string_lossy()),
    ];
    if let Some(team) = team {
        parts.push("--team".to_string());
        parts.push(shell_arg(team));
    }
    parts.extend(required_flags.iter().map(|flag| (*flag).to_string()));
    parts.join(" ")
}

fn shell_arg(raw: &str) -> String {
    if !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':'))
    {
        raw.to_string()
    } else {
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}
