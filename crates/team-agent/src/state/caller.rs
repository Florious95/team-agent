//! Resolve the calling process, not the terminal named by a request. The native
//! tmux address is a locator; the process tree and the published lifetime bind it.
use std::path::Path;

use serde_json::{json, Value};

use crate::leader::types::ProviderAttribution;
use crate::lifecycle::carrier;
use crate::provider::Provider;
use crate::tmux_backend::{self, TmuxBackend};
use crate::topology::same_endpoint;
use crate::transport::{PaneInfo, Transport};

pub(crate) const CONFLICT: &str =
    "invalid_caller_tuple: terminal or binding does not match the calling process";
pub(crate) const LOST: &str = "leader scope could not be verified; no team selected";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Binding {
    pub team: String,
    pub agent: String,
    pub session: Option<String>,
    generation: Value,
}

#[derive(Default)]
pub(crate) struct Caller {
    pub terminal: Option<(String, PaneInfo)>,
    pub member: Option<Binding>,
    pub leaders: Vec<Binding>,
    pub managed_team: Option<String>,
    pub retained: Vec<String>,
    pub displaced: bool,
    pub other_worker_workspace: Option<std::path::PathBuf>,
    pub provider: Option<Provider>,
    rechecking: bool,
}

fn ancestors() -> Vec<u32> {
    let mut chain = vec![std::process::id()];
    let mut parent = crate::platform::process::current_parent_pid();
    while let Some(pid) = parent.filter(|pid| *pid > 1 && !chain.contains(pid)) {
        chain.push(pid);
        #[cfg(target_os = "linux")]
        let next = team_agent_contract::host::process::process_parent_birth(pid)
            .ok()
            .map(|(parent, _)| parent);
        #[cfg(not(target_os = "linux"))]
        let next = crate::platform::argv::parent_pid(pid);
        parent = next;
    }
    chain
}

pub(crate) fn owns_process(pane: &PaneInfo) -> bool {
    pane.pane_pid.is_some_and(|pid| ancestors().contains(&pid))
}

fn observe(socket: &str, pane: &str, chain: &[u32]) -> Result<PaneInfo, &'static str> {
    TmuxBackend::for_tmux_endpoint(socket)
        .list_targets()
        .map_err(|_| CONFLICT)?
        .into_iter()
        .find(|info| {
            info.pane_id.as_str() == pane && info.pane_pid.is_some_and(|pid| chain.contains(&pid))
        })
        .ok_or(CONFLICT)
}

pub(crate) fn resolve(workspace: &Path) -> Result<Caller, &'static str> {
    let (state, caller) = observed_workspace(workspace)?;
    verify_scope(workspace, &state, caller)
}

fn observed_workspace(workspace: &Path) -> Result<(Value, Caller), &'static str> {
    let state = if super::persist::runtime_state_path(workspace).is_file() {
        crate::direct_delivery::snapshot(workspace).map_err(|_| CONFLICT)?
    } else {
        Value::Null
    };
    let caller = from_state(&state)?;
    Ok((state, caller))
}

fn verify_scope(
    workspace: &Path,
    state: &Value,
    mut caller: Caller,
) -> Result<Caller, &'static str> {
    if let Some((socket, info)) = &caller.terminal {
        // Session ownership is a fence, not a credential. A lost worker row
        // on our own server cannot turn its live process into an operator.
        if caller.member.is_none() {
            if let Some(owner) = TmuxBackend::for_tmux_endpoint(socket)
                .session_owner(&info.session)
                .map_err(|_| CONFLICT)?
            {
                if same_path(workspace, &owner.workspace) {
                    return Err(CONFLICT);
                }
                caller.other_worker_workspace = Some(owner.workspace.into());
            }
        }
    }
    for binding in caller.member.iter().chain(&caller.leaders) {
        let team = state["teams"].get(&binding.team).unwrap_or(state);
        if team["workspace"]
            .as_str()
            .is_some_and(|path| !same_path(workspace, path))
        {
            return Err(CONFLICT);
        }
    }
    Ok(caller)
}

pub(crate) enum ToolOrigin {
    Bound(Binding),
    Pending(WorkerOrigin),
}

pub(crate) struct WorkerOrigin {
    pub team: String,
    pub agent: String,
    socket: String,
    pane: String,
    pid: u32,
    birth: String,
}

pub(crate) fn tool_origin(workspace: &Path) -> Option<ToolOrigin> {
    let (state, caller) = observed_workspace(workspace).ok()?;
    if caller.member.is_some() || !caller.leaders.is_empty() {
        return verify_scope(workspace, &state, caller)
            .ok()?
            .tool_binding()
            .map(ToolOrigin::Bound);
    }
    if !caller.retained.is_empty() || caller.displaced {
        return None;
    }
    // The window locates a possible launch. It cannot authorize a tool call.
    let (socket, pane) = caller.terminal?;
    let mut teams = state["teams"].as_object()?.iter().filter(|(_, team)| {
        team["session_name"] == pane.session.as_str()
            && endpoint(team, &Value::Null).is_some_and(|path| same_endpoint(&socket, &path))
            && team["workspace"]
                .as_str()
                .is_some_and(|path| same_path(workspace, path))
    });
    let (key, _) = teams.next()?;
    if teams.next().is_some() {
        return None;
    }
    let pid = pane.pane_pid?;
    Some(ToolOrigin::Pending(WorkerOrigin {
        team: key.clone(),
        agent: pane.window_name?.as_str().to_owned(),
        socket,
        pane: pane.pane_id.as_str().to_owned(),
        pid,
        birth: carrier::birth_identity(pid)?,
    }))
}

impl WorkerOrigin {
    pub(crate) fn published(&self, workspace: &Path) -> Result<Option<Binding>, &'static str> {
        let (state, current) = observed_workspace(workspace)?;
        let (socket, live) = current.terminal.ok_or(CONFLICT)?;
        if !same_endpoint(&self.socket, &socket)
            || live.pane_id.as_str() != self.pane
            || live.pane_pid != Some(self.pid)
            || carrier::birth_identity(self.pid).as_ref() != Some(&self.birth)
        {
            return Err(CONFLICT);
        }
        let Some(binding) = current.member else {
            return if current.leaders.is_empty() {
                Ok(None)
            } else {
                Err(CONFLICT)
            };
        };
        let team = &state["teams"][&self.team];
        let row = &team["agents"][&self.agent];
        if binding.team != self.team
            || binding.agent != self.agent
            || !same_path(workspace, team["workspace"].as_str().ok_or(CONFLICT)?)
            || row["pane_birth_identity"] != self.birth
            || row["status"] != "running"
        {
            return Err(CONFLICT);
        }
        Ok(Some(binding))
    }
}

fn same_path(workspace: &Path, candidate: &str) -> bool {
    workspace
        .canonicalize()
        .ok()
        .zip(Path::new(candidate).canonicalize().ok())
        .is_some_and(|(a, b)| a == b)
}

pub(crate) fn from_state(state: &Value) -> Result<Caller, &'static str> {
    let mut caller = Caller::default();
    let pane = std::env::var("TMUX_PANE").ok().filter(|s| !s.is_empty());
    if pane.is_none() && !state.is_object() {
        return Ok(caller);
    }
    let chain = ancestors();
    if let Some(pane) = pane {
        let socket = tmux_backend::socket_name_from_tmux_env().ok_or(CONFLICT)?;
        let info = observe(&socket, &pane, &chain)?;
        caller.terminal = Some((socket, info));
    }
    if let Some(teams) = state["teams"].as_object().filter(|teams| !teams.is_empty()) {
        for (key, team) in teams {
            caller.match_team(key, team, &chain)?;
        }
    } else if state.is_object() {
        caller.match_team(&super::projection::team_state_key(state), state, &chain)?;
    }
    if let Some((_, pane)) = &caller.terminal {
        let observed = crate::leader::attribute_command_provider(
            pane.current_command.as_deref().unwrap_or_default(),
        );
        if caller
            .provider
            .zip(observed)
            .is_some_and(|(bound, actual)| !crate::leader::provider_matches(bound, actual))
        {
            return Err(CONFLICT);
        }
    }
    Ok(caller)
}

fn endpoint(team: &Value, row: &Value) -> Option<String> {
    row["native_endpoint"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(row)).map(|v| v.0))
        .or_else(|| tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(team)).map(|v| v.0))
}

impl Binding {
    /// Recheck only the captured team, never rediscover a caller or select a
    /// new foreground team on an established connection.
    pub fn is_current(&self, workspace: &Path, state: &Value) -> bool {
        let team = match state["teams"].as_object() {
            Some(teams) if !teams.is_empty() => &state["teams"][&self.team],
            _ if super::projection::team_state_key(state) == self.team => state,
            _ => return false,
        };
        let mut current = Caller {
            rechecking: true,
            ..Caller::default()
        };
        team["workspace"]
            .as_str()
            .is_none_or(|path| same_path(workspace, path))
            && current.match_team(&self.team, team, &ancestors()).is_ok()
            && current.tool_binding().as_ref() == Some(self)
    }
}

impl Caller {
    fn matches(&mut self, team: &Value, row: &Value, chain: &[u32]) -> Result<bool, &'static str> {
        let pid = carrier::pane_pid(row);
        let ancestor = pid.is_some_and(|pid| chain.contains(&pid));
        if self.rechecking {
            // The endpoint, pane and nonce are pinned by the launch receipt.
            // The kernel must still place us under this exact published lifetime.
            return Ok(pid.is_some_and(|pid| {
                ancestor && carrier::observe(row, pid).state == carrier::CarrierState::Possible
            }));
        }
        let Some(pane) = row["pane_id"]
            .as_str()
            .or_else(|| row["native_pane"].as_str())
        else {
            return if ancestor { Err(CONFLICT) } else { Ok(false) };
        };
        if !ancestor
            && self
                .terminal
                .as_ref()
                .is_none_or(|(_, info)| info.pane_id.as_str() != pane)
        {
            return Ok(false);
        }
        let Some(socket) = endpoint(team, row) else {
            return if ancestor { Err(CONFLICT) } else { Ok(false) };
        };
        if self.terminal.is_none() && ancestor {
            let info = observe(&socket, pane, chain)?;
            self.terminal = Some((socket.clone(), info));
        }
        let Some((endpoint, info)) = &self.terminal else {
            return Ok(false);
        };
        if info.pane_id.as_str() != pane || !same_endpoint(endpoint, &socket) {
            return if ancestor { Err(CONFLICT) } else { Ok(false) };
        }
        let nonce = row["binding_nonce"].as_str().filter(|s| !s.is_empty());
        if nonce.is_some_and(|expected| {
            info.leader_env
                .get(tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                .map(String::as_str)
                != Some(expected)
        }) {
            return Err(CONFLICT);
        }
        let pid = pid.ok_or(CONFLICT)?;
        if info.pane_pid != Some(pid)
            || carrier::observe(row, pid).state != carrier::CarrierState::Possible
        {
            return Err(CONFLICT);
        }
        Ok(true)
    }

    fn match_team(&mut self, key: &str, team: &Value, chain: &[u32]) -> Result<(), &'static str> {
        let shutdown = team["status"] == "shutdown";
        for (id, row) in team["agents"].as_object().into_iter().flatten() {
            // The observed pane process is in the caller's chain. A stopped seat
            // outside that chain can share its tmux address, not its binding.
            if shutdown
                && row["status"] == "stopped"
                && carrier::pane_pid(row).is_some_and(|pid| pid > 1 && !chain.contains(&pid))
            {
                continue;
            }
            if !self.matches(team, row, chain)? {
                continue;
            }
            if self.member.is_some()
                || row["agent_id"].as_str().is_some_and(|agent| agent != id)
                || row["owner_team_id"]
                    .as_str()
                    .is_some_and(|team| team != key)
                || team["workspace"]
                    .as_str()
                    .zip(row["spawn_cwd"].as_str())
                    .is_some_and(|(workspace, cwd)| !same_path(Path::new(workspace), cwd))
                || matches!(
                    row["status"].as_str(),
                    Some("stopped" | "removed" | "failed" | "spawn_failed" | "terminated" | "dead")
                )
            {
                return Err(CONFLICT);
            }
            if row["runtime_family"] != "contract"
                || !matches!(row["provider"].as_str(), Some("kiro" | "cursor"))
            {
                self.record_provider(row)?;
            }
            self.member = Some(Binding {
                team: key.to_string(),
                agent: id.clone(),
                session: None,
                generation: json!([
                    endpoint(team, row),
                    row["pane_id"],
                    row["native_pane"],
                    row["binding_nonce"],
                    row["provider"],
                    row["pane_pid"],
                    row["pane_birth_identity"],
                    row["spawn_epoch"],
                    row["spawned_at"],
                    row["generation"],
                    row["pi_editor_generation"],
                    row["contract_instance"]
                ]),
            });
        }
        let receiver = &team["leader_receiver"];
        let owner = &team["team_owner"];
        let client = &team["leader_client"];
        let launched = self.matches(team, client, chain)?;
        let retained = shutdown && receiver.is_null();
        let record = if retained { owner } else { receiver };
        if !retained && receiver["status"] != "attached" || !self.matches(team, record, chain)? {
            self.displaced |= launched;
            return Ok(());
        }
        if self.member.as_ref().is_some_and(|m| m.team == key)
            || owner["pane_id"].is_string() && owner["pane_id"] != record["pane_id"]
            || owner["leader_session_uuid"].is_string()
                && owner["leader_session_uuid"] != record["leader_session_uuid"]
            || owner["owner_epoch"].is_number() && owner["owner_epoch"] != record["owner_epoch"]
            || owner["tmux_socket"]
                .as_str()
                .zip(record["tmux_socket"].as_str())
                .is_some_and(|(left, right)| !same_endpoint(left, right))
        {
            return Err(CONFLICT);
        }
        if launched && client["leader_session_uuid"] != record["leader_session_uuid"] {
            return Err(CONFLICT);
        }
        if record["provider_attribution"] == "attributed" || launched {
            self.record_provider(record)?;
        }
        if retained {
            // Only implicit selection needs a unique team. An explicit restart
            // still passes through the selected team's physical owner gate.
            self.retained.push(key.to_owned());
        } else {
            let binding = Binding {
                team: key.to_string(),
                agent: "leader".into(),
                session: record["leader_session_uuid"].as_str().map(str::to_owned),
                generation: json!([
                    endpoint(team, record),
                    record["pane_id"],
                    record["provider"],
                    record["pane_pid"],
                    record["pane_birth_identity"],
                    record["binding_nonce"],
                    record["owner_epoch"]
                ]),
            };
            if launched {
                if self.managed_team.replace(key.to_owned()).is_some() {
                    return Err(CONFLICT);
                }
                self.leaders.insert(0, binding);
            } else {
                self.leaders.push(binding);
            }
        }
        Ok(())
    }

    fn record_provider(&mut self, row: &Value) -> Result<(), &'static str> {
        let provider = row["provider"]
            .as_str()
            .and_then(crate::provider::wire::parse_provider)
            .ok_or("provider_unresolved")?;
        if self
            .provider
            .replace(provider)
            .is_some_and(|other| !crate::leader::provider_matches(other, provider))
        {
            return Err(CONFLICT);
        }
        Ok(())
    }

    pub fn launch_provider(&self) -> (Provider, ProviderAttribution) {
        match self.provider.or_else(|| {
            self.terminal
                .as_ref()
                .and_then(|(_, pane)| crate::leader::attribute_pane_provider(pane))
        }) {
            Some(provider) => (provider, ProviderAttribution::Attributed),
            None => (
                crate::leader::GENERIC_LEADER_PROVIDER,
                ProviderAttribution::GenericExternalCli,
            ),
        }
    }

    pub fn tool_binding(self) -> Option<Binding> {
        self.member.or_else(|| {
            if self.managed_team.is_none() && self.leaders.len() != 1 {
                return None;
            }
            self.leaders
                .into_iter()
                .next()
                .filter(|leader| leader.session.is_some())
        })
    }
}
