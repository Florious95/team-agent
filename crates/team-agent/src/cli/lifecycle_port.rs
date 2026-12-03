#![deny(dead_code, unused_imports, unused_variables)]

mod pane_authority;
// Declare shutdown entry points directly in the port, including the library-only transport seam.
include!("lifecycle_port/shutdown.rs");
mod shutdown_ownership;
mod shutdown_run;
mod shutdown_residuals;
mod shutdown_anchor;
mod shutdown_state;
mod agent_ops;
mod errors;
mod quick_start_receipt;
mod restart_receipt;
#[cfg(test)]
mod tests;

pub use agent_ops::{clone_agent, fork_agent, remove_agent, reset_agent, restart, stop_agent};
pub use shutdown_anchor::collect_state_leader_anchor_pane_ids;
pub(crate) use quick_start_receipt::compact_quick_start_value;
pub use restart_receipt::restart_value;
pub(crate) use restart_receipt::compact_restart_value;
#[cfg(test)]
pub(crate) use crate::lifecycle::reaper::{with_process_table_test_probe, with_pid_liveness_test_probe};

use pane_authority::pane_authority_refusal_value;
use errors::error_value;
use quick_start_receipt::quick_start_value;
use restart_receipt::append_restart_binding_guidance;
use std::path::Path;
use crate::model::enums::Provider;
use crate::cli::types::{CliError, LeaderLauncherArgs};
use serde_json::{Value, json};

/// `runtime.quick_start`(`cmd_quick_start` 委派)。返回 `{ok, summary, ...}` 稳定形状。
pub fn quick_start(
    workspace: &Path,
    agents_dir: &Path,
    name: Option<&str>,
    team_id: Option<&str>,
    yes: bool,
    backend: Option<&str>,
) -> Result<Value, CliError> {
    match crate::lifecycle::quick_start_in_workspace_with_backend(
        workspace, agents_dir, name, yes, team_id, backend,
    ) {
        Ok(report) => Ok(match quick_start_receipt::start_capture(workspace, &report) {
            Some(capture) => quick_start_receipt::render_quick_start(report, Some(capture)),
            None => quick_start_value(report),
        }),
        Err(e) => Ok(error_value(e)),
    }
}
///
/// `runtime.start_leader`(`codex`/`claude` passthrough + `cmd_codex`/`cmd_claude`)。
pub fn start_leader(
    provider: Provider,
    provider_args: &[String],
    cwd: &Path,
    attach: &LeaderLauncherArgs,
) -> Result<Value, CliError> {
    let attach_session = attach
        .attach_session
        .as_ref()
        .map(|name| crate::transport::SessionName::new(name.clone()));
    let mut prepared = match crate::leader::start::prepare_leader_start_with_nested_attach(
        provider,
        provider_args,
        cwd,
        attach.attach_existing,
        attach.confirm_attach,
        attach_session.as_ref(),
        attach.external_leader,
        attach.allow_nested_attach,
    ) {
        Ok(prepared) => prepared,
        Err(crate::leader::start::PrepareLeaderStartError::PaneAuthorityRefused(refusal)) => {
            return Ok(pane_authority_refusal_value(provider, attach, &refusal));
        }
        Err(crate::leader::start::PrepareLeaderStartError::Leader(
            crate::leader::LeaderError::Prompt(error),
        )) => return Ok(error.report()),
        Err(crate::leader::start::PrepareLeaderStartError::Leader(error)) => {
            return Err(CliError::Runtime(error.to_string()));
        }
    };
    let outcome = match crate::leader::start::execute_prepared_leader_start(&mut prepared, cwd) {
        Ok(outcome) => outcome,
        Err(crate::leader::LeaderError::Prompt(error)) => return Ok(error.report()),
        Err(error) => return Err(CliError::Runtime(error.to_string())),
    };
    let plan = prepared.plan();
    let ok = match outcome.status {
        crate::leader::LeaderLaunchStatus::Exited => outcome.exit_code == Some(0),
        crate::leader::LeaderLaunchStatus::Detached => true,
        crate::leader::LeaderLaunchStatus::NotStarted => false,
    };
    let leader_attach_command = if outcome.reason.as_deref() == Some("PaneWorkspaceMismatch") {
        Some("team-agent claim-leader".to_string())
    } else {
        leader_attach_command_for_plan(cwd, &plan)
    };
    Ok(json!({
        "ok": ok,
        "provider": provider,
        "mode": plan.mode,
        "leader_topology": if plan.is_external_leader { "external" } else { "managed" },
        "is_external_leader": plan.is_external_leader,
        "leader_window": plan.leader_window.as_ref().map(|window| window.as_str().to_string()),
        "leader_attach_command": leader_attach_command,
        "status": outcome.status,
        "exit_code": outcome.exit_code,
        "reason": outcome.reason,
        "attach_existing": attach.attach_existing,
        "confirm_attach": attach.confirm_attach,
        "attach_session": attach.attach_session,
        "session_name": plan.session_name.as_ref().map(|session| session.as_str().to_string()),
    }))
}

pub(crate) fn leader_attach_command_for_plan(
    cwd: &Path,
    plan: &crate::leader::LeaderStartPlan,
) -> Option<String> {
    if plan.is_external_leader {
        return None;
    }
    let session = plan.session_name.as_ref()?;
    let window = plan.leader_window.as_ref()?;
    crate::tmux_backend::attach_command_for_workspace(cwd, session, window.as_str())
}

pub(crate) fn heal_leader_after_lifecycle(value: &mut Value, workspace: &Path, team: Option<&str>) {
    if value.get("ok").and_then(Value::as_bool) != Some(true) { return; }
    let (_detail, bound, reason, claim) = crate::lifecycle::restart::restart_leader_public_bind_with_receipt(workspace, team, &json!({}));
    if let Some(claim) = claim { value["leader_claim_receipt"] = claim; }
    value["leader_bind_ok"] = json!(bound);
    if let Some(reason) = reason { value["leader_bind_reason"] = json!(reason); }
    else if let Some(object) = value.as_object_mut() { object.remove("leader_bind_reason"); }
    if value.get("leader_receiver_attached").is_some() {
        for key in ["leader_receiver_attached", "attached_receiver", "all_attached_receiver"] {
            if value.get(key).is_some() { value[key] = json!(bound); }
        }
        if let Some(readiness) = value.get_mut("readiness").and_then(Value::as_object_mut) {
            readiness.insert("leader_receiver_attached".into(), json!(bound));
        }
        value["summary"] = json!(if bound { "Team started; leader bound" } else { "Team started; leader binding pending" });
    }
    if !bound { append_restart_binding_guidance(value, workspace, team); }
}
