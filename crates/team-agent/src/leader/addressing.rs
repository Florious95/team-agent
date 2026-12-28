//! Canonical leader conversations in one workspace, independent of discovery.
use super::occupancy::Probes;
use super::registry;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Eq, Hash, PartialEq)]
pub(crate) enum Conversation {
    Pane(PathBuf, String),
    Host(u32, String),
    AppServer(String, String),
    Mailbox(String),
}

impl Conversation {
    pub(crate) fn pane(socket: &str, pane: &str) -> Self {
        Self::Pane(super::occupancy::socket_key(socket), pane.into())
    }

    #[cfg(unix)]
    pub(crate) fn host(
        workspace: &Path,
        key: &str,
        team: &Value,
        published: bool,
    ) -> Result<Self, String> {
        use super::start::rpc;
        let receiver = &team["leader_receiver"];
        let unavailable = "leader_probe_unavailable";
        let pid = rpc::process::pid(receiver).ok_or(unavailable)?;
        if receiver["workspace"] != json!(workspace) || rpc::process::alive(receiver) != Some(true)
        {
            return Err(unavailable.into());
        }
        let session = if receiver["host"] == "external" {
            rpc::external::probe(receiver).map_err(|_| unavailable)?;
            let external = &receiver["external"];
            external["native_session"]
                .as_str()
                .or_else(|| external["session"].as_str())
                .ok_or(unavailable)?
                .to_owned()
        } else {
            let directory = crate::direct_delivery::Directory {
                workspace: workspace.into(),
                team: Some(key.into()),
                state: team.clone(),
            };
            let client =
                crate::pi_rpc::Client::resolve(&directory, "leader").map_err(|_| unavailable)?;
            // Discovery checks publication. A workspace lookup only needs the native proof.
            let proof = if published {
                client.ready()
            } else {
                client.probe()
            }
            .map_err(|_| unavailable)?;
            if proof.cwd != workspace {
                return Err(unavailable.into());
            }
            proof.session_id
        };
        Ok(Self::Host(pid, session))
    }

    pub(crate) fn app_server(receiver: &Value) -> Result<Self, String> {
        let unavailable = "leader_probe_unavailable";
        let binding =
            crate::codex_app_server::binding_from_receiver(receiver).map_err(|_| unavailable)?;
        let probe = crate::codex_app_server::attach_probe(&binding.socket, &binding.thread_id)
            .map_err(|_| unavailable)?;
        if probe.session_id != binding.session_id || probe.cwd != binding.cwd {
            return Err(unavailable.into());
        }
        Ok(Self::AppServer(binding.socket, binding.thread_id))
    }
}

/// Only group endpoints which the caller has already verified as live.
pub(crate) fn representatives<'a>(
    state: &'a Value,
    groups: HashMap<Conversation, Vec<&'a str>>,
) -> impl Iterator<Item = (&'a str, Vec<&'a str>)> {
    groups.into_values().map(move |mut keys| {
        keys.sort_unstable();
        let key = state["active_team_key"]
            .as_str()
            .filter(|k| keys.contains(k))
            .unwrap_or(keys[0]);
        (key, keys)
    })
}

pub(crate) struct Leader {
    pub team: String,
    pub teams: Vec<String>,
    pub receiver: Value,
    parent: Option<String>,
    pub recorded_parent: Option<String>,
}

pub(crate) fn live(workspace: &Path, state: &Value) -> Vec<Leader> {
    collect(workspace, state, &mut Probes::new(), HashMap::new())
}

pub(super) fn collect(
    workspace: &Path,
    state: &Value,
    probes: &mut Probes,
    mut observed: HashMap<String, Conversation>,
) -> Vec<Leader> {
    let Some(teams) = state["teams"].as_object() else {
        return Vec::new();
    };
    let mut groups = HashMap::<_, Vec<&str>>::new();
    for (key, team) in teams {
        if team["leader_receiver"].is_null() {
            continue;
        }
        let id = observed
            .remove(key)
            .or_else(|| registry::classify_team(workspace, key, team, None, probes).ok());
        if let Some(id) = id {
            groups.entry(id).or_default().push(key);
        }
    }

    let mut primary = HashMap::new();
    let mut leaders = BTreeMap::new();
    for (key, keys) in representatives(state, groups) {
        primary.extend(keys.iter().map(|&team| (team, key)));
        leaders.insert(
            key,
            Leader {
                team: key.into(),
                teams: keys.into_iter().map(String::from).collect(),
                receiver: teams[key]["leader_receiver"].clone(),
                recorded_parent: teams[key]["parent_team_key"].as_str().map(String::from),
                parent: None,
            },
        );
    }

    // Skip retired teams and other teams of the same conversation. Never follow
    // a pointer into another workspace or infer an edge from the spelling.
    let mut parents = BTreeMap::new();
    for &key in leaders.keys() {
        let mut cursor = key;
        let mut seen = HashSet::new();
        while seen.insert(cursor) {
            let Some(parent) = teams
                .get(cursor)
                .and_then(|t| t["parent_team_key"].as_str())
            else {
                break;
            };
            if let Some(&other) = primary.get(parent).filter(|&&other| other != key) {
                parents.insert(key, other);
                break;
            }
            cursor = parent;
        }
    }
    // Collapsing teams can itself introduce a cycle. Detach only its members,
    // not unrelated descendants that happen to feed into it.
    let mut done = HashSet::new();
    for &key in leaders.keys() {
        let mut path = Vec::new();
        let mut cursor = key;
        while done.insert(cursor) {
            path.push(cursor);
            let Some(&next) = parents.get(cursor) else {
                path.clear();
                break;
            };
            cursor = next;
        }
        if let Some(start) = path.iter().position(|&k| k == cursor) {
            for member in &path[start..] {
                parents.remove(member);
            }
        }
    }
    let mut children = HashMap::<_, Vec<_>>::new();
    for &key in leaders.keys().rev() {
        children
            .entry(parents.get(key).copied())
            .or_default()
            .push(key);
    }
    let mut stack = children.remove(&None).unwrap_or_default();
    let mut ordered = Vec::new();
    while let Some(key) = stack.pop() {
        if let Some(mut leader) = leaders.remove(key) {
            leader.parent = parents.get(key).map(|&k| k.to_owned());
            ordered.push(leader);
            stack.extend(children.remove(&Some(key)).unwrap_or_default());
        }
    }
    ordered
}

pub(crate) fn quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

impl Leader {
    fn command(&self, workspace: &Path) -> String {
        format!(
            "team-agent send leader 'message' --workspace {} --team {}",
            quote(&workspace.to_string_lossy()),
            quote(&self.team)
        )
    }

    pub(crate) fn candidate(&self, workspace: &Path) -> Value {
        let mut row =
            json!({"team_key":self.team,"advisory":true,"command":self.command(workspace)});
        if let Some(parent) = &self.recorded_parent {
            row["parent_team_key"] = json!(parent);
        }
        row
    }
}

/// Filtering does not change the representative or the workspace-wide count.
pub(crate) fn lines(
    workspace: &Path,
    leaders: &[Leader],
    visible: Option<&HashSet<&str>>,
) -> Vec<String> {
    let mut depths = HashMap::new();
    let mut lines = Vec::new();
    for leader in leaders {
        if visible.is_some_and(|keys| !leader.teams.iter().any(|key| keys.contains(key.as_str()))) {
            continue;
        }
        let (depth, note) = match &leader.parent {
            Some(parent) => match depths.get(parent) {
                Some(depth) => (depth + 1, String::new()),
                None => (1, format!(" (under {parent})")),
            },
            None => (1, String::new()),
        };
        depths.insert(&leader.team, depth);
        lines.push(format!(
            "{}{}{note}  {}",
            "  ".repeat(depth),
            leader.team,
            leader.command(workspace)
        ));
    }
    lines
}
