use super::{project_status_nodes, shell_quote, AttachContext, BriefNode};
use serde_json::{json, Map, Value};
use std::path::Path;

/// The CLI's concise JSON projection. `agent` filters the registered list but
/// never synthesizes an unregistered node.
pub(crate) fn status_brief_scoped(workspace: &Path, state: &Value, agent: Option<&str>) -> Value {
    let mut seats = Map::new();
    let mut nodes = project_status_nodes(workspace, state, agent, Some(&mut seats));
    let rpc = rpc_details(workspace, state, &mut nodes);
    json!({
        "contract_seats": seats,
        "nodes": nodes
            .into_iter()
            .map(|(node, _)| {
                let mut value = scoped_node_json(node, workspace, state);
                if let Some(details) = value["name"].as_str().and_then(|id| rpc.get(id)) {
                    value["pi_rpc_attach"] = details["pi_rpc_attach"].clone();
                    value["pending_message_count"] = details["pending_message_count"].clone();
                }
                value
            })
            .collect::<Vec<_>>()
    })
}

/// Human output keeps the legacy single-node form and groups shared attach
/// context only when multiple nodes make that repetition useful.
pub(crate) fn format_status_brief(workspace: &Path, state: &Value, agent: Option<&str>) -> String {
    let mut nodes = project_status_nodes(workspace, state, agent, None);
    let rpc = rpc_details(workspace, state, &mut nodes);
    let diagnostics = nodes.iter().filter(|(node, _)| node.observation_reason.is_some())
        .map(|(node, _)| {
            let value = scoped_node_json(node.clone(), workspace, state);
            format!("observation {}: {}; next_action: {}", node.name,
                value["observation_reason"].as_str().unwrap_or("observation_inconclusive"),
                value["next_action"].as_str().unwrap_or(""))
        }).collect::<Vec<_>>();
    let mut output = if nodes.len() <= 1 {
        nodes.into_iter().filter_map(|(node, _)| format_brief_node(&node.into_json()))
            .collect::<Vec<_>>().join("\n")
    } else { format_multi_node_brief(nodes) };
    for (name, details) in rpc {
        output.push_str(&format!(
            "\n{name} pending_message_count: {} pi_rpc_attach: {}",
            details["pending_message_count"],
            display_optional(&details["pi_rpc_attach"])
        ));
    }
    if !diagnostics.is_empty() {
        output.push('\n');
        output.push_str(&diagnostics.join("\n"));
    }
    if let Some(team) = state["active_team_key"].as_str() {
        let shared = crate::state::roster_siblings::shares_roster_with(workspace, state, team);
        if !shared.is_empty() {
            if !output.is_empty() { output.push('\n'); }
            output.push_str(&format!("shares roster with: {} (this team: {team})", shared.join(", ")));
            if let Some(message) = crate::state::roster_siblings::sibling_warning(workspace, state, team)["message"].as_str() {
                output.push_str(&format!("\nwarning: {message}"));
            }
        }
    }
    output
}

pub(super) fn format_brief_node(value: &Value) -> Option<String> {
    Some(format!(
        "name: {} provider: {} model: {} effort: {} runtime_status: {} activity: {} health: {} session_name: {} tmux_command: {}",
        value.get("name")?.as_str()?,
        value.get("provider")?.as_str()?,
        display_optional(value.get("model")?),
        display_optional(value.get("effort")?),
        value.get("runtime_status")?.as_str()?,
        value.get("activity")?.as_str()?,
        value.get("health")?.as_str()?,
        display_optional(value.get("session_name")?),
        display_optional(value.get("tmux_command")?),
    ))
}

pub(super) fn format_multi_node_brief(nodes: Vec<(BriefNode, Option<AttachContext>)>) -> String {
    let mut groups = Vec::<(String, String)>::new();
    for (_, context) in &nodes {
        let Some(context) = context else { continue };
        if !groups
            .iter()
            .any(|(endpoint, session)| endpoint == &context.endpoint && session == &context.session)
        {
            groups.push((context.endpoint.clone(), context.session.clone()));
        }
    }

    let mut lines = groups
        .iter()
        .enumerate()
        .map(|(index, (endpoint, session))| format_attach_template(index + 1, endpoint, session))
        .collect::<Vec<_>>();
    if !groups.is_empty() {
        lines.push(
            "TMUX templates: replace <target> with the window.pane part of the matching ATTACH value."
                .to_string(),
        );
    }
    lines.push(
        "NAME\tPROVIDER\tMODEL\tEFFORT\tRUNTIME_STATUS\tACTIVITY\tHEALTH\tSESSION_NAME\tATTACH"
            .to_string(),
    );
    for (node, context) in nodes {
        let attach = context
            .as_ref()
            .and_then(|context| {
                groups
                    .iter()
                    .position(|(endpoint, session)| {
                        endpoint == &context.endpoint && session == &context.session
                    })
                    .map(|index| format!("{}:{}.{}", index + 1, context.window, context.pane))
            })
            .unwrap_or_else(|| "null".to_string());
        lines.push(
            [
                escape_human_cell(&node.name),
                escape_human_cell(&node.provider),
                escape_human_cell(node.model.as_deref().unwrap_or("null")),
                escape_human_cell(node.effort.as_deref().unwrap_or("null")),
                escape_human_cell(&node.runtime_status),
                escape_human_cell(&node.activity),
                escape_human_cell(&node.health),
                escape_human_cell(node.session_name.as_deref().unwrap_or("null")),
                escape_human_cell(&attach),
            ]
            .join("\t"),
        );
    }
    lines.join("\n")
}

fn format_attach_template(group: usize, endpoint: &str, session: &str) -> String {
    let flag = if Path::new(endpoint).is_absolute() {
        "-S"
    } else {
        "-L"
    };
    let target = format!("{session}:<target>");
    format!(
        "TMUX[{group}] tmux {flag} {} attach -t {}",
        shell_quote(endpoint),
        shell_quote(&target)
    )
}

fn escape_human_cell(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn rpc_details(
    workspace: &Path,
    state: &Value,
    nodes: &mut [(BriefNode, Option<AttachContext>)],
) -> Map<String, Value> {
    let mut details = Map::new();
    #[cfg(unix)]
    for (node, _) in nodes {
        use crate::lifecycle::launch::rpc_worker;
        let row = &super::registered_scope(state)["agents"][&node.name];
        if !crate::pi_rpc::selected(row) || node.runtime_status != "running" {
            continue;
        }
        let team = crate::state::projection::team_state_key(state);
        let pending = match rpc_worker::probe(workspace, &team, &node.name, row) {
            Ok(probe) => {
                node.activity = rpc_worker::activity(&probe).into();
                node.observation_reason = None;
                Some(probe.pending_message_count)
            }
            Err(_) => {
                node.runtime_status = "unknown".into();
                node.activity = "unknown".into();
                node.health = "unknown".into();
                node.observation_reason = Some("pi_rpc_unverified");
                None
            }
        };
        details.insert(
            node.name.clone(),
            json!({
                "pi_rpc_attach": crate::pi_rpc::attach_command(workspace, &team, &node.name),
                "pending_message_count": pending,
            }),
        );
    }
    details
}

fn display_optional(value: &Value) -> String {
    value
        .as_str()
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_string())
}

fn scoped_node_json(node: BriefNode, workspace: &Path, state: &Value) -> Value {
    let mut value = node.into_json();
    #[cfg(unix)]
    if value["observation_reason"] == "native_authority_missing" {
        value["next_action"] = json!(crate::contract_runtime::backend::authority_recovery_action(
            workspace, &crate::state::projection::team_state_key(state), value["name"].as_str().unwrap_or_default()));
        return value;
    }
    if value["observation_reason"] == "pane_missing" {
        value["next_action"] = json!(format!("team-agent restart {} --workspace {} --team {} --json",
            shell_quote(value["name"].as_str().unwrap_or_default()), shell_quote(&workspace.to_string_lossy()),
            shell_quote(&crate::state::projection::team_state_key(state))));
        return value;
    }
    if let Some(reason) = value["observation_reason"].as_str() {
        let guidance = match reason {
            "pane_process_exited" => "pane process exit confirmed; inspect saved session and Leader binding before explicit start",
            "startup_not_yet_observed" | "native_runtime_not_ready" => "wait for startup convergence and recheck this scope; do not reset on unknown",
            _ => "inspect this scope's observation and identity; do not infer process exit or retry lifecycle from unknown alone",
        };
        value["next_action"] = json!(format!(
            "team-agent doctor --workspace {} --team {} --json; {guidance}",
            shell_quote(&workspace.to_string_lossy()),
            shell_quote(&crate::state::projection::team_state_key(state)),
        ));
    }
    value
}
