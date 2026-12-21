use super::{owner_gate::realpath_like, ownership::read_owner_value};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::{Path, PathBuf}};

fn rosters(workspace: &Path, state: &Value) -> BTreeMap<PathBuf, Vec<String>> {
    let mut folders = BTreeMap::<_, Vec<_>>::new();
    for (key, row) in state["teams"].as_object().into_iter().flatten() {
        if let Some(dir) = row["team_dir"].as_str().filter(|s| !s.is_empty()) {
            folders.entry(realpath_like(&workspace.join(dir))).or_default().push(key.clone());
        }
    }
    for teams in folders.values_mut() { teams.sort(); }
    folders
}

pub(crate) fn shared_rosters(workspace: &Path, state: &Value, team: Option<&str>) -> Value {
    Value::Array(rosters(workspace, state).into_iter()
        .filter(|(_, keys)| keys.len() > 1 && team.is_none_or(|t| keys.iter().any(|key| key == t)))
        .map(|(path, keys)| json!({"roster": path, "teams": keys})).collect())
}

fn team_folder(workspace: &Path, state: &Value, team: &str) -> Option<PathBuf> {
    state["teams"][team]["team_dir"].as_str().filter(|s| !s.is_empty()).map(|dir| workspace.join(dir))
}

pub(crate) fn shares_roster_with(workspace: &Path, state: &Value, team: &str) -> Vec<String> {
    let Some(path) = team_folder(workspace, state, team) else { return Vec::new() };
    rosters(workspace, state).remove(&realpath_like(&path)).unwrap_or_default()
        .into_iter().filter(|key| key != team).collect()
}

pub(crate) fn captured_siblings(workspace: &Path, state: &Value, team: &str, source: &Path) -> Vec<Value> {
    captured_siblings_with_starter(workspace, state, team, source, None)
}

pub(crate) fn captured_siblings_with_starter(workspace: &Path, state: &Value, team: &str, source: &Path,
    starter: Option<&super::caller::Caller>) -> Vec<Value> {
    let roster = realpath_like(&workspace.join(source));
    let mut registry = None;
    let owner = read_owner_value(state, team);
    let same_field = |a: &Value, b: &Value, key: &str| a[key].as_str().is_some_and(|s| !s.is_empty() && b[key].as_str() == Some(s));
    fn socket(record: &Value) -> Option<&str> {
        ["tmux_socket", "tmux_endpoint"].into_iter().find_map(|k| record[k].as_str().filter(|s| !s.is_empty()))
    }
    rosters(workspace, state).remove(&roster).unwrap_or_default().into_iter()
        .filter(|key| key != team)
        .filter_map(|key| {
            let agents: BTreeMap<_, _> = state["teams"][&key]["agents"].as_object().into_iter().flatten()
                .filter_map(|(id, row)| Some((id, row["session_id"].as_str().filter(|s| !s.is_empty())?))).collect();
            if agents.is_empty() { return None }
            let sibling = read_owner_value(state, &key);
            let same = match starter {
                Some(caller) => {
                    caller.leaders.iter().any(|leader| leader.team == key)
                        || caller.retained.contains(&key)
                }
                None => owner.zip(sibling).is_some_and(|(a,b)| same_field(a, b, "pane_id") || same_field(a, b, "leader_session_uuid")),
            };
            let ownership = if same { "same_leader" } else if sibling.is_some_and(|sibling| registry.get_or_insert_with(||
                crate::leader::registry::list_with_unreadable(Some(workspace), &mut Vec::new()))
                .iter().any(|(entry, status, reason)| {
                    if starter.is_none() {
                        return *status == "LIVE" && entry.team_key == key;
                    }
                    // A legacy app-server registration can still block a restart hint
                    // when its thread can't be probed. This never grants a live route.
                    let legacy_claim = reason.as_deref() == Some("leader_probe_unavailable")
                        && entry.channel.get("host").is_none()
                        && entry.channel["transport_kind"].as_str().unwrap_or(&entry.transport_kind) == "codex_app_server";
                    (*status == "LIVE" || legacy_claim)
                        && (same_field(sibling, &entry.channel, "leader_session_uuid")
                            || same_field(sibling, &entry.channel, "pane_id") && socket(sibling).zip(socket(&entry.channel))
                                .is_none_or(|(a, b)| crate::topology::same_endpoint(a, b)))
                })) {
                "another_live_leader"
            } else { "none" };
            let seats = agents.into_iter().map(|(agent, id)| json!({"agent":agent,"session_id":id})).collect::<Vec<_>>();
            Some(json!({"team":key,"roster":roster,"owner":ownership,"seats":seats}))
        }).collect()
}

pub(crate) fn sibling_warning(workspace: &Path, state: &Value, team: &str) -> Value {
    let Some(path) = team_folder(workspace, state, team) else { return Value::Null };
    let teams: Vec<_> = captured_siblings(workspace, state, team, &path).into_iter()
        .filter(|row| row["owner"] != "another_live_leader").collect();
    if teams.is_empty() { return Value::Null }
    let details = teams.iter().map(|row| {
        let agents = row["seats"].as_array().into_iter().flatten().filter_map(|s| s["agent"].as_str()).collect::<Vec<_>>();
        format!("this workspace also has team {} with captured seats {} on the same roster folder {}",
            row["team"].as_str().unwrap_or(""), agents.join(", "), row["roster"].as_str().unwrap_or(""))
    }).collect::<Vec<_>>().join("; ");
    json!({"message":format!("{details}; this answer is about team {team}"), "teams":teams})
}
