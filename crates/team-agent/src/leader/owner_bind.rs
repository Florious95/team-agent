//!
//! leader::owner_bind — Family A 正源 owner 绑定 + leader 身份上下文派生
//! (state / derive)。

use std::path::Path;

use serde_json::{json, Value};

use crate::model::ids::{LeaderSessionUuid, OwnerEpoch, TeamKey};
use crate::provider::Provider;
use crate::tmux_backend::TmuxBackend;
use crate::transport::{PaneField, PaneId, PaneInfo, SessionName, Target, Transport};

use super::helpers::{get_path_str, now_ts, prefix, resolve_workspace_for_hash};
use super::{
    ClaimedVia, LeaderError, LeaderEvent, LeaderIdentity, LeaderSessionUuidSource, LeaseReason,
    OwnerBindResult, ProviderAttribution, TeamOwner,
};

/// Reuse only the selected team's identity; otherwise derive it from this workspace.
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub fn leader_identity_context(
    workspace: &Path,
    team: Option<&str>,
    state: Option<&Value>,
) -> Result<LeaderIdentity, LeaderError> {
    let team_md = workspace.join("TEAM.md");
    let declared = if team.is_none() && team_md.try_exists()? {
        let (metadata, _) = crate::compiler::read_front_matter(&team_md)?;
        metadata.get("name").and_then(crate::model::yaml::Value::as_str)
            .filter(|name| !name.trim().is_empty()).map(str::to_owned)
    } else { None };
    let team_id = TeamKey::new(team.map(str::to_owned).or(declared)
        .or_else(|| state.map(crate::state::projection::team_state_key))
        .unwrap_or_else(|| "current".to_string()));
    // A different team's projected/root UUID must not seed this leader identity.
    let state = state.and_then(|state| {
        if let Some(teams) = state.get("teams").and_then(Value::as_object).filter(|teams| !teams.is_empty()) {
            teams.get(team_id.as_str()).filter(|entry| entry.is_object())
        } else {
            let recorded = ["team_key", "active_team_key"].iter()
                .find_map(|key| state.get(*key).and_then(Value::as_str));
            recorded.is_none_or(|key| key == team_id.as_str()).then_some(state)
        }
    });
    let workspace_abspath = resolve_workspace_for_hash(workspace);
    let machine_fingerprint = state
        .and_then(|s| get_path_str(s, &["team_owner", "machine_fingerprint"]))
        .unwrap_or_default();
    let os_user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();

    if let Some(state_uuid) = state
        .and_then(|s| get_path_str(s, &["team_owner", "leader_session_uuid"]))
        .or_else(|| {
            state.and_then(|s| get_path_str(s, &["leader_receiver", "leader_session_uuid"]))
        })
    {
        return Ok(LeaderIdentity {
            leader_session_uuid: serde_json::from_value(Value::String(state_uuid))?,
            leader_session_uuid_source: LeaderSessionUuidSource::Derived,
            machine_fingerprint,
            workspace_abspath,
            os_user,
            team_id,
        });
    }
    let leader_session_uuid = LeaderSessionUuid::derive(
        &machine_fingerprint,
        &workspace_abspath.to_string_lossy(),
        &os_user,
        team_id.as_str(),
    )?;
    Ok(LeaderIdentity {
        leader_session_uuid,
        leader_session_uuid_source: LeaderSessionUuidSource::Derived,
        machine_fingerprint,
        workspace_abspath,
        os_user,
        team_id,
    })
}

// ── leader::binding — Family A 正源 owner 绑定 + derive_leader_session_uuid ──

/// `bind_owner_from_caller_pane`(card §49;`leader_binding.py:46`)。Family A 正源 owner 绑定:
/// 使用已核实的调用进程与同一 tmux 端点上的实际窗格。
/// 缺 `$TMUX_PANE` → refuse + `owner.bind_refused`(`reason=caller_pane_missing`)。
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub fn bind_owner_from_caller_pane(
    workspace: &Path,
    team_id: &TeamKey,
    override_uuid: Option<&LeaderSessionUuid>,
) -> Result<OwnerBindResult, LeaderError> {
    let event_log = crate::event_log::EventLog::new(workspace);
    let Some(pane) = std::env::var("TMUX_PANE").ok().filter(|p| !p.is_empty()) else {
        let hint = "run team-agent from inside your leader pane (the tmux pane you want to own this team).";
        event_log.write(
            LeaderEvent::OwnerBindRefused.name(),
            json!({
                "reason": serde_json::to_value(LeaseReason::CallerPaneMissing)?,
                "caller_pane_id": "",
                "caller_current_command": "",
                "team_id": team_id.as_str(),
                "hint": hint,
            }),
        )?;
        return Ok(OwnerBindResult {
            ok: false,
            owner: None,
            caller_pane_id: PaneId::new(""),
            caller_current_command: String::new(),
            team_id: team_id.clone(),
            reason: Some(LeaseReason::CallerPaneMissing),
            hint: Some(hint.to_string()),
        });
    };
    let binding = crate::state::caller::resolve(workspace)
        .map_err(|reason| LeaderError::Validation(reason.to_string()))?;
    let caller_current_command = binding.terminal.as_ref()
        .and_then(|(_, info)| info.current_command.clone()).filter(|cmd| !cmd.is_empty())
        .ok_or_else(|| LeaderError::Validation("command_unobservable".into()))?;
    let (provider, attribution) = binding.launch_provider();
    let machine_fingerprint = String::new();
    let os_user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let identity = family_a_identity(
        workspace,
        team_id,
        override_uuid,
        &machine_fingerprint,
        &os_user,
    )?;
    let derived_leader_session_uuid = identity.leader_session_uuid.clone();
    let owner = TeamOwner {
        pane_id: PaneId::new(pane.clone()),
        provider,
        provider_attribution: Some(attribution),
        machine_fingerprint: machine_fingerprint.clone(),
        leader_session_uuid: Some(identity.leader_session_uuid),
        owner_epoch: OwnerEpoch::FIRST,
        claimed_at: now_ts(),
        claimed_via: ClaimedVia::ClaimLeader,
        os_user: Some(os_user),
    };
    emit_owner_bound_event(
        workspace,
        &PaneId::new(pane.clone()),
        &caller_current_command,
        &derived_leader_session_uuid,
        team_id,
        None,
    )?;
    Ok(OwnerBindResult {
        ok: true,
        owner: Some(owner),
        caller_pane_id: PaneId::new(pane),
        caller_current_command,
        team_id: team_id.clone(),
        reason: None,
        hint: None,
    })
}

/// `emit_owner_bound_event`(`leader_binding.py:162`)。成功绑定后的审计 hook
/// (`owner.bound_from_caller_pane`;只写 uuid 短前缀,不泄全 uuid)。
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn emit_owner_bound_event(
    workspace: &Path,
    caller_pane_id: &PaneId,
    caller_current_command: &str,
    derived_leader_session_uuid: &LeaderSessionUuid,
    team_id: &TeamKey,
    old_leader_session_uuid: Option<&LeaderSessionUuid>,
) -> Result<(), LeaderError> {
    crate::event_log::EventLog::new(workspace).write(
        LeaderEvent::OwnerBoundFromCallerPane.name(),
        json!({
            "caller_pane_id": caller_pane_id.as_str(),
            "caller_current_command": caller_current_command,
            "derived_uuid_prefix": prefix(derived_leader_session_uuid.as_str(), 12),
            "old_uuid_prefix": old_leader_session_uuid.map_or("", |u| prefix(u.as_str(), 12)),
            "team_id": team_id.as_str(),
        }),
    )?;
    Ok(())
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn family_a_identity(
    workspace: &Path,
    team_id: &TeamKey,
    override_uuid: Option<&LeaderSessionUuid>,
    machine_fingerprint: &str,
    os_user: &str,
) -> Result<LeaderIdentity, LeaderError> {
    if let Some(uuid) = override_uuid {
        return Ok(LeaderIdentity {
            leader_session_uuid: uuid.clone(),
            leader_session_uuid_source: LeaderSessionUuidSource::Override,
            machine_fingerprint: machine_fingerprint.to_string(),
            workspace_abspath: resolve_workspace_for_hash(workspace),
            os_user: os_user.to_string(),
            team_id: team_id.clone(),
        });
    }

    let workspace_abspath = resolve_workspace_for_hash(workspace);
    let leader_session_uuid = LeaderSessionUuid::derive(
        machine_fingerprint,
        &workspace_abspath.to_string_lossy(),
        os_user,
        team_id.as_str(),
    )?;
    Ok(LeaderIdentity {
        leader_session_uuid,
        leader_session_uuid_source: LeaderSessionUuidSource::Derived,
        machine_fingerprint: machine_fingerprint.to_string(),
        workspace_abspath,
        os_user: os_user.to_string(),
        team_id: team_id.clone(),
    })
}

// NOTE: `derive_leader_session_uuid`(`leader_binding.py:146`)已由
// `model::ids::LeaderSessionUuid::derive` 字节对齐实现(含 NUL 拒绝 + golden 测试)——
// 此 lane REUSE 之,不重声明。

#[cfg(test)]
mod e11_provider_bind_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    // E11 层2:copilot leader 命令必须绑成 Provider::Copilot(此前缺臂 → _ => Codex 误绑)。
    #[test]
    fn copilot_command_binds_copilot_not_codex() {
        assert_eq!(
            super::super::attribute_command_provider("copilot --banner -C /ws"),
            Some(Provider::Copilot)
        );
        assert_eq!(
            super::super::attribute_command_provider("/opt/homebrew/bin/copilot"),
            Some(Provider::Copilot)
        );
    }


    #[test]
    fn known_commands_map_via_single_source() {
        assert_eq!(
            super::super::attribute_command_provider("claude"),
            Some(Provider::ClaudeCode)
        );
        assert_eq!(
            super::super::attribute_command_provider("codex"),
            Some(Provider::Codex)
        );
        assert_eq!(
            super::super::attribute_command_provider("fake"),
            Some(Provider::Fake)
        );
    }

    // E11 层2:未知命令不再静默默认 codex —— attribution → None,wire → ""。
    #[test]
    fn unknown_command_is_none_not_silent_codex() {
        assert_eq!(
            super::super::attribute_command_provider("node /some/thing.js"),
            None
        );
        assert_eq!(
            super::super::attribute_command_provider("totally-unknown"),
            None
        );
    }
}

#[cfg(test)]
mod claim_pi_carrier_tests {
    use super::*;


    // Any external CLI with no native adapter leads through the generic dialect;
    // a known binary is never downgraded to it.
    #[test]
    fn unattributed_command_binds_generic_external_cli_leader() {
        use crate::leader::provider_attribution::GENERIC_LEADER_PROVIDER;
        for command in [
            "aider",
            "node",
            "bash",
            "zsh",
            "totally-unknown",
        ] {
            assert_eq!(
                super::super::attribute_command_provider(command)
                    .unwrap_or(GENERIC_LEADER_PROVIDER),
                GENERIC_LEADER_PROVIDER,
                "{command}"
            );
        }
        assert_eq!(
            super::super::attribute_command_provider("codex"),
            Some(Provider::Codex)
        );
        // M34: Antigravity is adapted; its public command and native image are attributed.
        for command in ["agy", "antigravity"] {
            assert_eq!(super::super::attribute_command_provider(command), Some(Provider::Agy), "{command}");
        }
        assert_eq!(
            crate::provider::wire::provider_wire(GENERIC_LEADER_PROVIDER),
            "claude"
        );
    }
}
