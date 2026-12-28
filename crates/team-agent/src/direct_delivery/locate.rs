//! Read-only endpoint discovery. Filter successful leaders after grouping so a
//! match on a secondary team never changes which endpoint represents it.
use super::{
    directory_with_reason, field, native_output, snapshot_with_reason, tmux, AddressError,
    Directory,
};
use crate::leader::addressing::{self, Conversation};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

/// List proven live endpoints and explain unavailable worker addresses.
pub fn locate(workspace: &Path, team: Option<&str>) -> Result<Value, String> {
    locate_filtered(workspace, team, None, false).map_err(|error| error.message)
}

pub(crate) fn locate_filtered(
    workspace: &Path,
    team: Option<&str>,
    search: Option<&str>,
    all: bool,
) -> Result<Value, AddressError> {
    let state = snapshot_with_reason(workspace)?;
    let teams = state
        .get("teams")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());
    let selectors = if let Some(team) = team {
        vec![Some(team)]
    } else if let Some(teams) = teams {
        teams.keys().map(|key| Some(key.as_str())).collect()
    } else if [
        "agents",
        "leader",
        "leader_receiver",
        "team_key",
        "team_id",
        "team_name",
    ]
    .iter()
    .any(|key| state.get(key).is_some())
    {
        vec![None]
    } else {
        return Err(AddressError::new("team_key_not_found", "team not started"));
    };

    let search = search.map(str::to_lowercase);
    let query = search.as_deref();
    let mut endpoints = Vec::new();
    let mut unavailable = Vec::new();
    let mut groups = HashMap::<Conversation, Vec<&str>>::new();
    let mut ended = 0;
    let mut stopped = 0;
    let mut selected = None;
    for selector in selectors {
        let directory = directory_with_reason(workspace, selector)?;
        if team.is_some() {
            selected = directory.team.clone();
        }
        let terminal = field(&directory.state, "status")
            .is_some_and(crate::state::projection::team_status_is_terminal);
        for agent in std::iter::once("leader".to_string()).chain(directory.agents()) {
            let leader = agent == "leader";
            let info = directory.recipient(&agent).unwrap_or(&Value::Null);
            match observe(&directory, &agent) {
                Ok((item, conversation)) => {
                    if let (None, Some(key), Some(id)) = (team, selector, conversation) {
                        groups.entry(id).or_default().push(key);
                    }
                    // A terminal dialect can differ from its recorded provider.
                    let provider_match = query.is_some_and(|q| {
                        field(info, "provider").is_some_and(|name| name.to_lowercase() == q)
                    });
                    endpoints.push((item, provider_match));
                }
                Err(error) => {
                    if leader && !error.starts_with("leader_identity_") && !structured(info) {
                        continue;
                    }
                    let mut item = json!({"workspace":directory.workspace, "team":directory.team,
                        "agent":agent, "candidate":null, "delivery_error":error});
                    if !matches(&item, query) {
                        continue;
                    }
                    let deliberate =
                        !leader && (info["explicit_stop"] == true || info["status"] == "stopped");
                    if !all && terminal && (leader || deliberate || info["status"] != "running") {
                        ended += 1;
                    } else if !all && deliberate {
                        stopped += 1;
                    } else {
                        item["action"] = json!(directory.recovery_action(&agent, &error));
                        unavailable.push(item);
                    }
                }
            }
        }
    }

    let representatives: HashMap<_, _> = addressing::representatives(&state, groups).collect();
    let endpoints: Vec<_> = endpoints
        .into_iter()
        .filter_map(|(mut item, provider_match)| {
            if team.is_none() && teams.is_some() && item["agent"] == "leader" {
                let keys = representatives.get(item["team"].as_str()?)?;
                if keys.len() > 1 {
                    item["team_keys"] = json!(keys);
                }
            }
            (provider_match || matches(&item, query)).then_some(item)
        })
        .collect();

    let mut rosters =
        crate::state::roster_siblings::shared_rosters(workspace, &state, selected.as_deref());
    if query.is_some() {
        let listed: HashSet<_> = endpoints
            .iter()
            .chain(&unavailable)
            .flat_map(team_names)
            .collect();
        if let Some(rosters) = rosters.as_array_mut() {
            rosters.retain(|r| {
                r["teams"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|key| listed.contains(key))
            });
        }
    }
    let mut result =
        json!({"endpoints": endpoints, "unavailable":unavailable, "shared_rosters":rosters});
    if ended + stopped > 0 {
        result["hidden"] = json!({"ended_team_seats":ended,"stopped_seats":stopped});
    }
    Ok(result)
}

fn team_names(item: &Value) -> impl Iterator<Item = &str> {
    item["team"].as_str().into_iter().chain(
        item["team_keys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    )
}

fn matches(item: &Value, query: Option<&str>) -> bool {
    let Some(query) = query else { return true };
    team_names(item)
        .chain(item["agent"].as_str())
        .any(|name| name.to_lowercase().contains(query))
        || ["pane_id", "dialect", "provider"]
            .iter()
            .filter_map(|key| field(item, key))
            .any(|name| name.to_lowercase() == query)
}

fn structured(info: &Value) -> bool {
    #[cfg(unix)]
    if info.get("host").is_some() || crate::structured::managed(info) {
        return true;
    }
    info["transport_kind"] == "codex_app_server"
}

fn observe(directory: &Directory, agent: &str) -> Result<(Value, Option<Conversation>), String> {
    let recipient = directory.recipient(agent)?;
    let leader = agent == "leader";
    #[cfg(unix)]
    let team = directory.team.as_deref().unwrap_or_default();
    let mut item = json!({"workspace":directory.workspace,"team":directory.team,"agent":agent});
    #[cfg(unix)]
    if leader && recipient.get("host").is_some() {
        let id = Conversation::host(&directory.workspace, team, &directory.state, false)
            .map_err(|_| "structured leader not verified")?;
        item["provider"] = recipient["provider"].clone();
        item["host"] = recipient["host"].clone();
        item["transport_kind"] = recipient["mode"].clone();
        if recipient["host"] == "process" {
            item["attach"] = json!(crate::structured::attach_command(
                &directory.workspace,
                team,
                agent
            ));
        }
        return Ok((item, Some(id)));
    }
    if leader && recipient["transport_kind"] == "codex_app_server" {
        let id = Conversation::app_server(recipient)?;
        item["provider"] = recipient["provider"].clone();
        item["transport_kind"] = recipient["transport_kind"].clone();
        return Ok((item, Some(id)));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let endpoint = directory.endpoint(agent)?;
    if structured(recipient) {
        #[cfg(unix)]
        crate::pi_rpc::probe(
            &directory.workspace,
            directory.team.as_deref().ok_or("pi_rpc: team missing")?,
            agent,
        )?;
    } else {
        directory.verify_endpoint(agent, &endpoint, deadline)?;
    }
    let output = native_output(
        tmux(&endpoint.socket).args([
            "display-message",
            "-p",
            "-t",
            &endpoint.pane_id,
            "#{pane_dead}",
        ]),
        deadline,
    )?;
    if !output.success {
        return Err(format!("tmux observation failed: {}", output.stderr.trim()));
    }
    if output.stdout != "0\n" {
        return Err("pane_not_live".into());
    }

    item["socket"] = json!(endpoint.socket);
    item["pane_id"] = json!(endpoint.pane_id);
    item["dialect"] = json!(endpoint.dialect);
    #[cfg(unix)]
    if recipient.get("nested_worker").is_none() {
        if crate::pi_rpc::selected(recipient) {
            item["pi_rpc_attach"] = json!(crate::pi_rpc::attach_command(
                &directory.workspace,
                team,
                agent
            ));
        } else if crate::structured::managed(recipient) {
            item["attach"] = json!(crate::structured::attach_command(
                &directory.workspace,
                team,
                agent
            ));
        }
    }
    Ok((
        item,
        leader.then(|| Conversation::pane(&endpoint.socket, &endpoint.pane_id)),
    ))
}
