//! Mailbox leadership belongs to the team, not to an SSH connection. Only
//! the process handling the framed request has the corresponding authority.
use super::selector::{resolve_active_team_readonly, SelectedTeam, SelectorMode};
use serde_json::{json, Value};
use std::{path::Path, sync::OnceLock};

static CALL: OnceLock<String> = OnceLock::new();

pub(crate) fn enter(name: String) -> Option<()> {
    CALL.set(name).ok()
}
pub(crate) fn caller() -> Option<&'static str> {
    CALL.get().map(String::as_str)
}
pub(crate) fn is_node(record: &Value) -> bool {
    record["kind"] == "node"
}

pub(crate) fn attached(row: &Value) -> bool {
    let owner = &row["team_owner"];
    let receiver = &row["leader_receiver"];
    is_node(owner)
        && is_node(receiver)
        && owner["owner_epoch"].is_u64()
        && owner["owner_epoch"] == receiver["owner_epoch"]
}

pub(crate) fn row<'a>(state: &'a Value, team: &str) -> &'a Value {
    state["teams"].get(team).unwrap_or(state)
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-:".contains(&b)) {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

pub(crate) fn mismatch(workspace: &Path, team: &str) -> Value {
    let node = caller().map_or(String::new(), |name| format!(" --node {name}"));
    let action = format!(
        "team-agent claim-leader{node} --workspace {} --team {} --confirm",
        shell_quote(&workspace.to_string_lossy()),
        shell_quote(team)
    );
    json!({"ok":false,"status":"refused","reason":"team_owner_mismatch","error":"not_owner","action":action})
}

pub(crate) fn select(workspace: &Path, team: Option<&str>) -> Option<SelectedTeam> {
    resolve_active_team_readonly(workspace, team, SelectorMode::RuntimeOnly).ok()
}

/// Check before any lifecycle side effects, including retiring a coordinator.
/// Stop and previews deliberately do not acquire the vacant lease.
pub(crate) fn guard(workspace: &Path, team: Option<&str>, acquire: bool) -> Option<Value> {
    let selected = select(workspace, team)?;
    let node = is_node(&selected.state["team_owner"]);
    if caller().is_none() {
        return node.then(|| mismatch(&selected.run_workspace, &selected.team_key));
    }
    if node {
        return None;
    }
    if !crate::leader::lease::vacant(&selected.state) {
        return Some(mismatch(&selected.run_workspace, &selected.team_key));
    }
    // An empty workspace also resolves to "current". Only creation may
    // publish its first owner, never the pre-planning lifecycle guard.
    let state = &selected.state;
    let exists = state["teams"][&selected.team_key].is_object()
        || state["team_owner"].is_object()
        || state["session_name"].is_string()
        || state["agents"].as_object().is_some_and(|rows| !rows.is_empty());
    if acquire && exists {
        match crate::leader::lease::claim_node(&selected, false) {
            Ok(value) if value["ok"] == true => (),
            _ => return Some(mismatch(&selected.run_workspace, &selected.team_key)),
        }
    }
    None
}

pub(crate) fn cursor(workspace: &Path, team: Option<&str>) -> Option<String> {
    caller()?;
    let page = crate::inbox_store::read_after(workspace, "leader", 1, team, "end", None).ok();
    Some(
        page.as_ref()
            .and_then(|p| p["cursor"].as_str())
            .unwrap_or("0")
            .into(),
    )
}

pub(crate) fn replies(
    value: &mut Value,
    workspace: &Path,
    team: Option<&str>,
    cursor: Option<&str>,
    launch: bool,
) {
    let (Some(node), Some(cursor)) = (caller(), cursor) else {
        return;
    };
    if value["ok"] == false {
        return;
    }
    let Some(selected) = select(workspace, team) else {
        return;
    };
    if !attached(&selected.state) {
        return;
    }
    let workspace = shell_quote(&selected.run_workspace.to_string_lossy());
    let team = shell_quote(&selected.team_key);
    value["reply_command"] = json!(format!("team-agent inbox leader --node {node} --workspace {workspace} --team {team} --after {cursor} --wait 600 --json"));
    if launch
        && !value["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|step| step.get("leader_bind_ok").is_some()))
    {
        value["leader_bind_ok"] = json!(true);
    }
}
