//! Resolve the calling process, not the terminal named by a request. The native
//! tmux address is a locator; the process tree and the published lifetime bind it.
use std::path::Path;

use serde_json::{json, Value};

use crate::leader::types::ProviderAttribution;
use crate::lifecycle::carrier;
use crate::provider::Provider;
use crate::tmux_backend::{self, TmuxBackend};
use crate::topology::same_endpoint;
use crate::transport::{PaneInfo, Transport, TransportError};

pub(crate) const CONFLICT: &str =
    "invalid_caller_tuple: terminal or binding does not match the calling process";
pub(crate) const LOST: &str = "leader scope could not be verified; no team selected";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Binding {
    pub team: String,
    pub agent: String,
    pub session: Option<String>,
    generation: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_thread: Option<String>,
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

pub(crate) fn ancestors() -> Vec<u32> {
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

fn observe(socket: &str, pane: &str, chain: &[u32]) -> Option<PaneInfo> {
    TmuxBackend::for_tmux_endpoint(socket)
        .list_targets()
        .ok()?
        .into_iter()
        .find(|info| {
            info.pane_id.as_str() == pane && info.pane_pid.is_some_and(|pid| chain.contains(&pid))
        })
}

fn env_pane() -> Option<String> {
    std::env::var("TMUX_PANE").ok().filter(|s| !s.is_empty())
}

fn locate_terminal(pane: &str, chain: &[u32]) -> Option<(String, PaneInfo)> {
    let socket = tmux_backend::socket_name_from_tmux_env()?;
    let info = observe(&socket, pane, chain)?;
    Some((socket, info))
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) enum CaptureFailure {
    Conflict,
    Missing,
    Ambiguous,
    Unreadable,
}

pub(crate) type Capture = Result<Binding, CaptureFailure>;

pub(crate) fn capture(workspace: &Path) -> Capture {
    let state = read_state(workspace)?;
    let caller = resolve_state(workspace, state).map_err(|_| CaptureFailure::Conflict)?;
    let ambiguous = caller.leaders.len() > 1 && caller.managed_team.is_none();
    caller.tool_binding().ok_or(if ambiguous {
        CaptureFailure::Ambiguous
    } else {
        CaptureFailure::Missing
    })
}

pub(crate) fn resolve(workspace: &Path) -> Result<Caller, &'static str> {
    resolve_state(workspace, read_state(workspace).map_err(|_| CONFLICT)?)
}

pub(crate) fn resolve_sender(workspace: &Path) -> Result<Caller, &'static str> {
    let state = read_state(workspace).unwrap_or(Value::Null);
    let chain = ancestors();
    let terminal = env_pane().and_then(|pane| locate_terminal(&pane, &chain));
    #[cfg(unix)]
    let state = refresh_pi(workspace, state, terminal.as_ref(), &chain)?;
    let mut caller = match_records(&state, &chain, terminal).map_err(|_| CONFLICT)?;
    caller.other_worker_workspace = session_workspace(&caller)
        .unwrap_or(None)
        .filter(|owner| !same_path(workspace, owner))
        .map(Into::into);
    check_workspace(workspace, &state, caller)
}

fn read_state(workspace: &Path) -> Result<Value, CaptureFailure> {
    match super::persist::runtime_state_path(workspace).try_exists() {
        Ok(false) => Ok(Value::Null),
        Ok(true) => {
            crate::direct_delivery::snapshot(workspace).map_err(|_| CaptureFailure::Unreadable)
        }
        Err(_) => Err(CaptureFailure::Unreadable),
    }
}

// A new MCP server can be the first caller after a toggle. Refresh only
// the pane actually containing this invocation, before capturing authority.
#[cfg(unix)]
fn refresh_pi(
    workspace: &Path,
    state: Value,
    terminal: Option<&(String, PaneInfo)>,
    chain: &[u32],
) -> Result<Value, &'static str> {
    let Some((socket, pane)) = terminal else {
        return Ok(state);
    };
    let mut changed = false;
    for (key, team) in state["teams"].as_object().into_iter().flatten() {
        let workers = team["agents"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, row)| (id.as_str(), row));
        for (id, row) in workers.chain([("leader", &team["leader_receiver"])]) {
            if row["provider"] != "pi"
                || crate::structured::managed(row)
                || row["pane_id"] != pane.pane_id.as_str()
                || !endpoint(team, row).is_some_and(|bound| same_endpoint(&bound, socket))
            {
                continue;
            }
            let d =
                crate::direct_delivery::directory(workspace, Some(key)).map_err(|_| CONFLICT)?;
            let e = d.endpoint(id).map_err(|_| CONFLICT)?;
            if e.pane_id != pane.pane_id.as_str() || !same_endpoint(&e.socket, socket) {
                return Err(CONFLICT);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let pi =
                crate::direct_delivery::pi_pane::observe(&e, deadline).map_err(|_| CONFLICT)?;
            changed |= pi.bind(&d, &e, Some(chain)).map_err(|_| CONFLICT)?;
        }
    }
    if changed {
        read_state(workspace).map_err(|_| CONFLICT)
    } else {
        Ok(state)
    }
}

fn resolve_state(workspace: &Path, state: Value) -> Result<Caller, &'static str> {
    let chain = ancestors();
    let terminal = env_pane()
        .map(|pane| locate_terminal(&pane, &chain).ok_or(CONFLICT))
        .transpose()?;
    #[cfg(unix)]
    let state = refresh_pi(workspace, state, terminal.as_ref(), &chain)?;
    let mut caller = match_records(&state, &chain, terminal)?;
    if let Some(owner) = session_workspace(&caller).map_err(|_| CONFLICT)? {
        // Session ownership is a fence, not a credential. A lost worker row
        // on our own server cannot turn its live process into an operator.
        if same_path(workspace, &owner) {
            return Err(CONFLICT);
        }
        caller.other_worker_workspace = Some(owner.into());
    }
    check_workspace(workspace, &state, caller)
}

fn session_workspace(caller: &Caller) -> Result<Option<String>, TransportError> {
    let (None, Some((socket, info))) = (&caller.member, &caller.terminal) else {
        return Ok(None);
    };
    let owner = TmuxBackend::for_tmux_endpoint(socket).session_owner(&info.session)?;
    Ok(owner.map(|owner| owner.workspace))
}

fn check_workspace(
    workspace: &Path,
    state: &Value,
    caller: Caller,
) -> Result<Caller, &'static str> {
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

fn same_path(workspace: &Path, candidate: &str) -> bool {
    workspace
        .canonicalize()
        .ok()
        .zip(Path::new(candidate).canonicalize().ok())
        .is_some_and(|(a, b)| a == b)
}

pub(crate) fn from_state(state: &Value) -> Result<Caller, &'static str> {
    let pane = env_pane();
    if pane.is_none() && !state.is_object() {
        return Ok(Caller::default());
    }
    let chain = ancestors();
    let terminal = pane
        .map(|pane| locate_terminal(&pane, &chain).ok_or(CONFLICT))
        .transpose()?;
    match_records(state, &chain, terminal)
}

fn match_records(
    state: &Value,
    chain: &[u32],
    terminal: Option<(String, PaneInfo)>,
) -> Result<Caller, &'static str> {
    let mut caller = Caller {
        terminal,
        ..Caller::default()
    };
    if let Some(teams) = state["teams"].as_object().filter(|teams| !teams.is_empty()) {
        for (key, team) in teams {
            caller.match_team(key, team, chain)?;
        }
    } else if state.is_object() {
        caller.match_team(&super::projection::team_state_key(state), state, chain)?;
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
    pub(crate) fn thread_matches(&self, meta: &Value) -> bool {
        self.codex_thread
            .as_deref()
            .is_none_or(|thread| self.agent == "leader" && meta["threadId"] == thread)
    }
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
        #[cfg(unix)]
        if row.get("host").is_some() {
            use crate::leader::start::rpc::process;
            if !process::pid(row).is_some_and(|pid| chain.contains(&pid)) {
                return Ok(false);
            }
            return Ok(process::native(row, chain));
        }
        // A pane address can outlive both its process and its tmux server.
        // Discard unrelated lifetimes before consulting any binding metadata.
        let Some(pid) = carrier::pane_pid(row).filter(|pid| chain.contains(pid)) else {
            return Ok(false);
        };
        if let Some(recorded) = row.get("pane_birth_identity") {
            let expected = recorded.as_str().ok_or(CONFLICT)?;
            if carrier::birth_identity(pid).ok_or(CONFLICT)? != expected {
                return Ok(false);
            }
        }
        if let Some(pi) = row.get("pi_occupant") {
            let pid = chain
                .iter()
                .copied()
                .find(|&p| pi["pid"] == p)
                .ok_or(CONFLICT)?;
            if carrier::birth_identity(pid).ok_or(CONFLICT)? != pi["birth"]
                || std::env::var("PI_SESSION_ID")
                    .ok()
                    .zip(pi["session"].as_str())
                    .is_some_and(|(current, bound)| current != bound)
            {
                return Err(CONFLICT);
            }
        }
        if self.rechecking {
            // The launch receipt pins the endpoint, pane, nonce and generation.
            return Ok(true);
        }
        let pane = row["pane_id"]
            .as_str()
            .or_else(|| row["native_pane"].as_str())
            .ok_or(CONFLICT)?;
        let socket = endpoint(team, row).ok_or(CONFLICT)?;
        if self.terminal.is_none() {
            let info = observe(&socket, pane, chain).ok_or(CONFLICT)?;
            self.terminal = Some((socket.clone(), info));
        }
        let (endpoint, info) = self.terminal.as_ref().ok_or(CONFLICT)?;
        if info.pane_id.as_str() != pane
            || !same_endpoint(endpoint, &socket)
            || info.pane_pid != Some(pid)
        {
            return Err(CONFLICT);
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
        Ok(true)
    }

    fn match_team(&mut self, key: &str, team: &Value, chain: &[u32]) -> Result<(), &'static str> {
        let shutdown = team["status"] == "shutdown";
        for (id, row) in team["agents"].as_object().into_iter().flatten() {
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
                || !matches!(
                    row["provider"].as_str(),
                    Some("kiro" | "cursor" | "codex_app_server")
                )
            {
                self.record_provider(row)?;
            }
            self.member = Some(Binding {
                team: key.to_string(),
                agent: id.clone(),
                session: None,
                codex_thread: None,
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
        #[cfg(unix)]
        if crate::structured::managed(record) {
            use crate::leader::start::rpc;
            if record["pi_rpc_team"] != key
                || !rpc::same_anchor(owner, record)
                || record["owner_epoch"] != team["owner_epoch"]
                || !rpc::process::native(record, chain)
                || !retained && !rpc::valid(team, key, record)
            {
                return Err(CONFLICT);
            }
        }
        let launched = launched || record["host"].is_string();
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
        if launched
            && !record["host"].is_string()
            && client["leader_session_uuid"] != record["leader_session_uuid"]
        {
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
                codex_thread: record["external"]["session"]
                    .as_str()
                    .filter(|_| record["provider"] == "codex")
                    .map(str::to_owned),
                generation: json!([
                    if record["host"].is_string() {
                        None
                    } else {
                        endpoint(team, record)
                    },
                    record["pane_id"],
                    record["provider"],
                    record["pane_pid"],
                    record["pane_birth_identity"],
                    record["binding_nonce"],
                    record["owner_epoch"],
                    record["host"],
                    record["host_pid"],
                    record["host_birth"],
                    record["nonce"],
                    record["external"]["session"]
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
