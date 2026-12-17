//! Leader context and unbound owner projection.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::lifecycle::profile_launch::parse_provider;
use crate::lifecycle::*;
use crate::model::enums::{AuthMode, PaneLiveness, Provider, ProviderEffort};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value};
use crate::state::persist::load_runtime_state;
use crate::transport::{PaneId, SessionName, Target, Transport, WindowName};

use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};

use super::*;





/// ---
/// purpose: TEAM.md 里写了 owner_team_id 时告知它被忽略
/// params:
///   runtime_team_key: 真正生效的 canonical 团队键
/// returns: TEAM.md 没写该字段时什么都不做；否则打印三行提示并写 spec.field_ignored 事件
/// ---
pub(super) fn warn_ignored_owner_team_id(
    workspace: &Path,
    team_dir: &Path,
    runtime_team_key: &str,
) {
    let Ok(Some(ignored)) = crate::compiler::ignored_owner_team_id_from_team_md(team_dir) else {
        return;
    };
    eprintln!(
        "Warning: ignored TEAM.md {}={}",
        ignored.field, ignored.value
    );
    eprintln!("Reason: owner identity is the canonical runtime team key ({runtime_team_key}), not TEAM.md front matter");
    eprintln!("Action: remove {} from TEAM.md", ignored.field);
    if let Err(err) = crate::event_log::EventLog::new(workspace).write(
        "spec.field_ignored",
        serde_json::json!({
            "field": ignored.field,
            "source": team_dir.join("TEAM.md").to_string_lossy().to_string(),
            "value": ignored.value,
            "warning": "ignored user-set owner_team_id",
            "reason": "owner identity is derived from the canonical runtime team key",
            "action": "remove owner_team_id from TEAM.md",
            "runtime_team_key": runtime_team_key,
        }),
    ) {
        eprintln!("Warning: spec.field_ignored event write failed: {err}");
    }
}

/// ---
/// purpose: 在没有 caller pane 的情况下种入一份 unbound owner 与 receiver
/// params:
///   launched: 待改写的 state
///   launched_key: 团队键
/// returns: 归因不出 provider 时直接返回不写，避免默认成某个 provider
/// ---
pub(super) fn seed_unbound_launched_owner(launched: &mut serde_json::Value, launched_key: &str) {
    let Some(owner) = unbound_launched_owner(launched, launched_key) else {
        return;
    };
    let Some(provider) = owner
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| !provider.is_empty())
    else {
        return;
    };
    let owner_epoch = 1u64;
    let receiver = serde_json::json!({
        "mode": "direct_tmux",
        "status": "unbound",
        "provider": provider,
        "leader_session_uuid": owner.get("leader_session_uuid").cloned().unwrap_or(serde_json::Value::Null),
        "owner_epoch": owner_epoch,
        "discovery": "quick_start",
    });
    // Stage 3a (identity-boundary unified plan, architect direction 2026-06-23):
    // route quick-start unbound seed through ownership repository.
    let record = crate::state::ownership::OwnershipWrite::new()
        .with_leader_receiver(receiver)
        .with_team_owner(owner)
        .with_owner_epoch(owner_epoch);
    crate::state::ownership::write_owner(launched, launched_key, record);
}

/// ---
/// purpose: 构造 unbound owner 记录
/// returns: provider 归因成功且能派生出 leader session uuid 时给出 owner JSON，否则 None
/// ---
pub(super) fn unbound_launched_owner(
    launched: &serde_json::Value,
    launched_key: &str,
) -> Option<serde_json::Value> {
    let provider = unbound_launched_provider(launched)?;
    let machine_fingerprint = launched
        .get("team_owner")
        .and_then(|owner| owner.get("machine_fingerprint"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let workspace = launched
        .get("workspace")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let os_user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let uuid = crate::model::ids::LeaderSessionUuid::derive(
        machine_fingerprint,
        workspace,
        &os_user,
        launched_key,
    )
    .ok()?;
    Some(serde_json::json!({
        "provider": provider,
        "machine_fingerprint": machine_fingerprint,
        "leader_session_uuid": uuid.as_str(),
        "owner_epoch": 1u64,
        "claimed_at": spawn_timestamp(),
        "claimed_via": "quick-start",
        "os_user": os_user,
    }))
}

/// ---
/// purpose: 归因 unbound owner 的 provider
/// returns: 未绑定时只沿用已记录的提供方，不以窗格号跨端点猜测。
/// ---
pub(super) fn unbound_launched_provider(launched: &serde_json::Value) -> Option<String> {
    launched
        .get("team_owner")
        .and_then(|owner| owner.get("provider"))
        .and_then(serde_json::Value::as_str)
        .filter(|provider| !provider.is_empty())
        .and_then(parse_provider)
        .and_then(provider_wire_string)
}

/// ---
/// purpose: 把 provider 枚举转成它的 wire 字符串
/// returns: 序列化得到的字符串，转换失败为 None
/// ---
pub(super) fn provider_wire_string(provider: Provider) -> Option<String> {
    serde_json::to_value(provider)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
}

/// ---
/// purpose: 定出 caller 的 provider wire 名
/// params:
///   lookup_pane_provider: 由 pane 反查 provider 的函数，便于测试替换
/// returns: caller 自报的 provider 优先，其次按 caller pane 反查；都不成为 None
/// ---
pub(super) fn caller_provider_for_seed_with_lookup(
    caller: &crate::state::owner_gate::CallerIdentity,
    lookup_pane_provider: impl Fn(&PaneId) -> Option<Provider>,
) -> Option<String> {
    if !caller.provider.is_empty() {
        if let Some(provider) = parse_provider(&caller.provider).and_then(provider_wire_string) {
            return Some(provider);
        }
    }
    (!caller.pane_id.is_empty())
        .then(|| PaneId::new(&caller.pane_id))
        .and_then(|pane| lookup_pane_provider(&pane))
        .and_then(provider_wire_string)
}

/// ---
/// purpose: 判断该 pane 是否已经是别的团队的 owner pane
/// params:
///   launched_key: 本次团队键，比较时被排除
/// returns: 存在另一团队的 team_owner.pane_id 等于它则为 true
/// ---
pub(super) fn owner_pane_belongs_to_other_team(
    existing: &serde_json::Value,
    launched_key: &str,
    pane: &str,
) -> bool {
    existing
        .get("teams")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|teams| {
            teams.iter().any(|(key, team)| {
                key != launched_key
                    && team
                        .get("team_owner")
                        .and_then(|owner| owner.get("pane_id"))
                        .and_then(serde_json::Value::as_str)
                        == Some(pane)
            })
        })
}

#[cfg(test)]
mod e22_unbound_owner_provider_tests {
    use super::*;
    use crate::state::owner_gate::CallerIdentity;

    #[test]
    fn unbound_owner_preserves_explicit_copilot_provider() {
        let mut launched = serde_json::json!({
            "workspace": "/tmp/team-agent-e22",
            "team_owner": {
                "provider": "copilot",
                "machine_fingerprint": "machine"
            }
        });

        seed_unbound_launched_owner(&mut launched, "team-e22");

        // Stage 3d: canonical owner/receiver at teams.team-e22.
        assert_eq!(
            launched
                .pointer("/teams/team-e22/team_owner/provider")
                .and_then(serde_json::Value::as_str),
            Some("copilot")
        );
        assert_eq!(
            launched
                .pointer("/teams/team-e22/leader_receiver/provider")
                .and_then(serde_json::Value::as_str),
            Some("copilot")
        );
    }

    #[test]
    fn unbound_owner_without_attributed_provider_does_not_default_codex() {
        let mut launched = serde_json::json!({
            "workspace": "/tmp/team-agent-e22",
            "team_owner": {
                "machine_fingerprint": "machine"
            }
        });

        seed_unbound_launched_owner(&mut launched, "team-e22");

        // Stage 3d: no receiver should be seeded at canonical location.
        assert!(
            launched
                .pointer("/teams/team-e22/leader_receiver")
                .is_none(),
            "unattributed unbound owner must not seed a codex receiver: {launched}"
        );
        assert!(
            launched
                .pointer("/teams/team-e22/team_owner/provider")
                .and_then(serde_json::Value::as_str)
                != Some("codex"),
            "unattributed unbound owner must not silently become codex: {launched}"
        );
    }

    fn caller(provider: &str, pane_id: &str) -> CallerIdentity {
        CallerIdentity {
            pane_id: pane_id.to_string(),
            tmux_socket: None,
            provider: provider.to_string(),
            machine_fingerprint: "machine".to_string(),
            leader_session_uuid: "leader-uuid".to_string(),
            leader_session_uuid_source: "derived".to_string(),
        }
    }

    #[test]
    fn env_seed_attributes_in_tmux_node_form_copilot_from_caller_pane() {
        let mut state = serde_json::json!({
            "workspace": "/tmp/team-agent-e22",
            "leader": {"provider": "copilot"},
        });

        assert!(seed_launched_owner_from_caller_with_provider_lookup(
            &mut state,
            caller("", "%0"),
            |pane| (pane.as_str() == "%0").then_some(Provider::Copilot),
        ));

        // Stage 3d: canonical owner/receiver at teams.<team_state_key>.
        // State has no team_key/team_dir/spec_path → fallback "current".
        let team_key = crate::state::projection::team_state_key(&state);
        assert_eq!(
            state["teams"][&team_key]["team_owner"]["provider"].as_str(),
            Some("copilot")
        );
        assert_eq!(
            state["teams"][&team_key]["leader_receiver"]["provider"].as_str(),
            Some("copilot")
        );
    }

    #[test]
    fn env_seed_unknown_caller_pane_does_not_default_codex() {
        let mut state = serde_json::json!({
            "workspace": "/tmp/team-agent-e22",
            "leader": {"provider": "copilot"},
        });

        assert!(seed_launched_owner_from_caller_with_provider_lookup(
            &mut state,
            caller("", "%0"),
            |_| None,
        ));
        let team_key = crate::state::projection::team_state_key(&state);
        assert_eq!(
            state["teams"][&team_key]["team_owner"]["pane_id"].as_str(),
            Some("%0")
        );
        assert_eq!(
            state["teams"][&team_key]["leader_receiver"]["pane_id"].as_str(),
            Some("%0")
        );
        assert!(
            state["teams"][&team_key]["leader_receiver"]["provider"].as_str() != Some("codex"),
            "unknown caller pane must not silently seed a codex receiver: {state}"
        );
        assert!(
            state["teams"][&team_key]["team_owner"]["provider"].as_str() != Some("codex"),
            "unknown caller pane must not silently become codex: {state}"
        );
    }
}
