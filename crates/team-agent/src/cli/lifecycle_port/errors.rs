use crate::cli::guidance::shell_quote;
use serde_json::{Value, json};

pub(super) fn error_value(error: crate::lifecycle::LifecycleError) -> Value {
    let message = error.to_string();
    let mut payload = json!({"ok": false, "error": message});
    if let Some(next_action) = error_next_action(&message) {
        payload["next_action"] = json!(next_action);
    }
    payload
}

/// E8 (N38): 把"错路常犯"的运行时错误指到正确出路(纯文案,无语义变更)。
/// 匹配 [`LifecycleError`] 的人读消息子串(`agent {id} not found` /
/// `agent id already exists` / `unknown worker agent id`),给出下一步命令。
pub(super) fn error_next_action(message: &str) -> Option<String> {
    // Missing spec/runtime is not an agent-id miss. Workspace paths often
    // contain "team-agent", so "not found"+"agent" must not win here.
    if message.contains("active team spec not found")
        || message.contains("missing spec for restart")
    {
        return Some(
            "no team spec or runtime was found in this workspace. \
             Prepare TEAM.md and its role files, then run `team-agent start --from .` \
             in that directory, or select an existing team's workspace.".into(),
        );
    }
    // Match only a concrete seat error, not profile/session not-found messages.
    let agent = message
        .strip_prefix("agent start requirement unmet: agent ")
        .and_then(|detail| detail.strip_suffix(" not found"))
        .or_else(|| message.split_once("agent id already exists: ").map(|(_, id)| id));
    if let Some(agent) = agent.filter(|id| !id.is_empty() && !id.starts_with('-')) {
        return Some(format!(
            "Start the selected agent with `team-agent start {}`; inspect status before retrying after a partial launch.",
            shell_quote(agent)
        ));
    }
    // stop/reset/fork 源撞"unknown worker agent id":拼写/团队选择错。
    if message.contains("unknown worker agent id") {
        return Some(
            "no such worker agent in this team. \
             Run `team-agent status` to list agent ids (check --team if multiple teams)".into(),
        );
    }
    None
}

pub(super) fn public_leader_bind_failure(
    stage: Option<&str>,
    reason: Option<&str>,
    _workers_spawned: bool,
) -> (&'static str, String, Option<String>) {
    match reason {
        Some("invalid_caller_tuple") => (
            "leader_bind_refused",
            "invalid_caller_tuple".to_string(),
            Some(
                "fix conflicting CALLER_* identity; do not run claim-leader".to_string(),
            ),
        ),
        Some("provider_unresolved") => (
            "leader_bind_refused",
            "provider_unresolved".to_string(),
            Some(
                "TEAM_AGENT_LEADER_PROVIDER names no known provider; unset it or set a known provider, then retry; do not run claim-leader"
                    .to_string(),
            ),
        ),
        Some("caller_pane_missing") => (
            "leader_binding_incomplete",
            "caller_pane_missing".to_string(),
            Some("run from the intended leader tmux pane; do not run claim-leader".to_string()),
        ),
        Some("registry_readback_unavailable")
        | Some("receiver_scope_unavailable")
        | Some("receiver_live_channel_unavailable")
        | Some("registry_identity_mismatch") => (
            "leader_binding_unknown",
            format!("{}:{}", stage.unwrap_or("bind"), reason.unwrap_or("unknown")),
            Some(
                "inspect the selected-team registry file and live leader channel; do not claim-leader"
                    .to_string(),
            ),
        ),
        Some("no_attached_owner") => (
            "leader_receiver_unbound",
            "no_attached_owner".to_string(),
            Some("team-agent claim-leader --confirm --json".to_string()),
        ),
        Some(reason) => (
            "leader_binding_unknown",
            format!("{}:{reason}", stage.unwrap_or("bind")),
            Some(
                "inspect the selected-team registry file and live leader channel; do not claim-leader"
                    .to_string(),
            ),
        ),
        None => (
            "leader_binding_unknown",
            "unclassified_bind_failure".to_string(),
            Some(
                "inspect the selected-team registry file and live leader channel; do not claim-leader"
                    .to_string(),
            ),
        ),
    }
}

pub(super) fn dirty_topology_next_actions(reason: &str, issue_ids: &[String], team: &str) -> Vec<String> {
    if reason == "worker_session_is_leader_session"
        || issue_ids
            .iter()
            .any(|id| id == "worker_session_is_leader_session")
    {
        return vec![
            "repair state.session_name to the worker session; it currently names the leader launcher session".to_string(),
            format!("team-agent doctor --team {team} --json"),
        ];
    }
    let mut actions = vec![format!("team-agent doctor --team {team} --json")];
    if issue_ids
        .iter()
        .any(|id| id.contains("socket") || id.contains("endpoint"))
    {
        actions.push(
            "repair tmux endpoint/socket split from the intended leader socket".to_string(),
        );
    }
    actions
}

pub(super) fn tmux_absent_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no server running")
        || lower.contains("no such file")
        || lower.contains("can't find session")
        || lower.contains("can't find pane")
        || lower.contains("can't find window")
}
