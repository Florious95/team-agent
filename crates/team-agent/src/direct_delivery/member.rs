//! CLI members can use a second team only through its own current leader binding.
//! Keep the selected row raw until admission, then deliver from that same snapshot.
use super::{matches_selector, read_snapshot, Directory};
use serde_json::{value::RawValue, Value};
use std::collections::BTreeMap;
use std::path::Path;

type Fields<'a> = BTreeMap<String, &'a RawValue>;

fn project(row: &RawValue, names: &[&str]) -> Option<Value> {
    let fields: Fields<'_> = serde_json::from_str(row.get()).ok()?;
    let mut result = serde_json::Map::new();
    for &name in names {
        if let Some(raw) = fields.get(name) {
            result.insert(name.into(), serde_json::from_str(raw.get()).ok()?);
        }
    }
    Some(Value::Object(result))
}

fn select<'a>(root: &'a RawValue, requested: Option<&str>) -> Option<(String, &'a RawValue)> {
    const SELECTORS: &[&str] = &["team_key", "session_name", "team_dir", "team_id", "team_name", "tmux_session", "spec_path"];
    let fields: Fields<'_> = serde_json::from_str(root.get()).ok()?;
    let teams: Fields<'_> = match fields.get("teams") {
        Some(raw) => serde_json::from_str(raw.get()).ok()?,
        None => BTreeMap::new(),
    };
    if teams.is_empty() {
        let identity = project(root, SELECTORS)?;
        let key = crate::state::projection::team_state_key(&identity);
        return requested.is_none_or(|s| matches_selector(s, &key, &identity)).then_some((key, root));
    }
    let Some(requested) = requested else {
        // Never consult foreign rosters to disambiguate a bare worker name.
        return if teams.len() == 1 { teams.into_iter().next() } else { None };
    };
    if let Some(&row) = teams.get(requested) {
        return Some((requested.to_owned(), row));
    }
    let mut matches = teams.into_iter().filter(|(key, row)| {
        project(row, SELECTORS).is_some_and(|identity| matches_selector(requested, key, &identity))
    });
    let matched = matches.next()?;
    matches.next().is_none().then_some(matched)
}

/// The boolean distinguishes the selected team's leader from the original member.
pub(crate) fn member_directory(
    home: &Path,
    member_team: &str,
    workspace: &Path,
    team: Option<&str>,
) -> Option<(Directory, bool)> {
    let workspace = crate::model::paths::canonical_run_workspace(workspace).ok()?;
    let local = workspace.canonicalize().ok()? == home.canonicalize().ok()?;
    let team = team.or(local.then_some(member_team));
    if local && team == Some(member_team) {
        return super::directory(&workspace, team).ok().map(|d| (d, false));
    }
    read_snapshot(&workspace, |bytes| {
        let root: &RawValue = serde_json::from_slice(bytes)?;
        let Some((key, row)) = select(root, team) else { return Ok(None) };
        let leader = !local || key != member_team;
        if leader {
            let Some(binding) = project(row, &[
                "workspace", "status", "owner_epoch", "team_owner", "leader_receiver",
                "tmux_socket", "tmux_endpoint",
            ]) else { return Ok(None) };
            if !crate::state::caller::leads_for_send(&workspace, &key, binding) {
                return Ok(None);
            }
        }
        let state = serde_json::from_str(row.get())?;
        Ok(Some((Directory { workspace: workspace.clone(), team: Some(key), state }, leader)))
    }).ok().flatten()
}
