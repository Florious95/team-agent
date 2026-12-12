use super::RegisteredNode;
use serde_json::Value;

pub(crate) fn registered_agent_exists(state: &Value, agent: &str) -> bool {
    registered_nodes(state, None)
        .iter()
        .any(|node| node.name == agent)
}

// A selected canonical team never falls back to stale top-level agents.
pub(super) fn registered_scope(state: &Value) -> &Value {
    state.get("active_team_key").and_then(Value::as_str)
        .and_then(|key| state.get("teams").and_then(|teams| teams.get(key))).unwrap_or(state)
}

pub(super) fn registered_nodes(state: &Value, selected: Option<&str>) -> Vec<RegisteredNode> {
    let defaults = registered_scope(state);
    let agents = defaults.get("agents").and_then(Value::as_object);
    let lifecycle = defaults.get("agent_lifecycle").and_then(Value::as_object);
    let Some(agents) = agents else {
        return Vec::new();
    };
    agents
        .iter()
        .filter(|(name, _)| selected.is_none_or(|selected| selected == name.as_str()))
        .filter(|(name, _)| {
            !lifecycle
                .and_then(|entries| entries.get(*name))
                .and_then(|entry| entry.get("state"))
                .and_then(Value::as_str)
                .is_some_and(|state| state == "retired")
        })
        .map(|(name, value)| registered_node(name, value, defaults))
        .collect()
}

fn registered_node(name: &str, value: &Value, state: &Value) -> RegisteredNode {
    let display = value.pointer("/display").unwrap_or(&Value::Null);
    let target = value.pointer("/target").unwrap_or(&Value::Null);
    let provider = string_at(value, &["provider"])
        .or_else(|| string_at(state, &["provider"]))
        .unwrap_or_else(|| "unknown".to_string());
    RegisteredNode {
        name: name.to_string(),
        provider,
        // Accepted launch settings, not pending role-file edits or guessed
        // provider defaults. Runtime liveness remains a separate signal.
        model: string_at(value, &["model"]),
        effort: string_at(value, &["effort"]),
        endpoint: endpoint(value).or_else(|| endpoint(state)),
        session: first_string(value, &["session_name", "session"])
            .or_else(|| {
                first_string(
                    display,
                    &["target_worker_session", "display_session", "linked_session"],
                )
            })
            .or_else(|| first_string(target, &["session_name", "session"]))
            .or_else(|| first_string(state, &["session_name"])),
        window: first_string(value, &["window_name", "window", "layout_window"])
            .or_else(|| first_string(display, &["window", "window_name", "layout_window"]))
            .or_else(|| first_string(target, &["window_name", "window", "layout_window"])),
        pane: first_string(value, &["pane_id"])
            .or_else(|| first_string(display, &["pane_id"]))
            .or_else(|| first_string(target, &["pane_id"])),
        lifecycle: string_at(value, &["status"]).map(|status| status.to_ascii_lowercase()),
    }
}

fn endpoint(value: &Value) -> Option<String> {
    first_string(value, &["tmux_endpoint", "tmux_socket", "socket"]).or_else(|| {
        first_string(
            value.pointer("/transport").unwrap_or(&Value::Null),
            &["tmux_endpoint", "tmux_socket", "endpoint", "socket"],
        )
    })
}

fn string_at(value: &Value, keys: &[&str]) -> Option<String> {
    first_string(value, keys)
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}
