//! Read-only addressing and a synchronous tmux actuator. No coordinator, ledger or receipts.

use crate::contract_runtime::delivery::non_composer;
use std::io::Write;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(crate) mod followup;
mod member;
pub(crate) use member::member_directory;
#[cfg(unix)]
pub(crate) mod pi_pane;
#[cfg(unix)]
mod pi_frame;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use team_agent_contract::contract::delivery::InputSurface;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing { Framed, Bare }

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectTarget {
    Unmanaged,
    Legacy,
    LegacyClaude,
    Native,
}

pub(crate) fn validate_bare_dialect(dialect: &str) -> Result<(), String> {
    if matches!(canonical_dialect(dialect).as_str(), "claude" | "codex" | "pi") { Ok(()) }
    else { Err(format!("--bare does not support dialect {dialect}")) }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub agent: String,
    pub socket: String,
    pub pane_id: String,
    pub dialect: String,
}

pub struct Directory {
    pub workspace: PathBuf,
    pub team: Option<String>,
    pub state: Value,
}

/// Read the published JSON snapshot without migrations, locks, SQLite or self-healing writes.
pub fn snapshot(workspace: &Path) -> Result<Value, String> {
    read_snapshot(workspace, |bytes| serde_json::from_slice(bytes))
}

/// Common seat-scope checks only need canonical team keys. Skip rosters, task
/// payloads and historical data. For an alias, delegate to the full resolver.
pub(crate) fn owner_scope_snapshot(workspace: &Path, owner: Option<&str>) -> Result<Value, String> {
    use serde_json::value::RawValue;
    use std::collections::BTreeMap;
    read_snapshot(workspace, |bytes| {
        let Ok(root) = serde_json::from_slice::<BTreeMap<String, &RawValue>>(bytes) else {
            return serde_json::from_slice(bytes);
        };
        let teams = root.get("teams").and_then(|raw|
            serde_json::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(raw.get()).ok());
        if let Some(teams) = teams.filter(|m| !m.is_empty()) {
            if owner.is_some_and(|id| !teams.contains_key(id.trim())) {
                return serde_json::from_slice(bytes); // legacy aliases live inside the rows
            }
            let keys = teams.into_keys().map(|key| (key, Value::Null)).collect();
            return Ok(json!({"teams": Value::Object(keys)}));
        }
        let mut identity = serde_json::Map::new();
        for key in ["team_key", "active_team_key", "team_dir", "spec_path", "session_name"] {
            if let Some(value) = root.get(key) {
                identity.insert(key.into(), serde_json::from_str(value.get())?);
            }
        }
        Ok(Value::Object(identity))
    })
}

fn read_snapshot<T>(workspace: &Path, decode: impl FnOnce(&[u8]) -> serde_json::Result<T>) -> Result<T, String> {
    let runtime = workspace.join(".team/runtime/state.json");
    let path = if runtime.exists() {
        runtime
    } else {
        workspace.join(".team/state.json")
    };
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Presentation lookup only: identify a team led by this terminal without changing scope.
pub(crate) fn leader_directory_for_terminal(workspace: &Path, socket: &str, pane: &str) -> Option<Directory> {
    leader_directory_matching(workspace, |_, leader| leader_target_is_sender(leader, Some(socket), Some(pane)))
}

fn leader_directory_matching(workspace: &Path, matches: impl Fn(&Directory, &Endpoint) -> bool) -> Option<Directory> {
    let workspace = crate::model::paths::canonical_run_workspace(workspace).ok()?;
    let state = snapshot(&workspace).ok()?;
    let mut teams: Vec<_> = state.get("teams").and_then(Value::as_object).into_iter()
        .flat_map(|teams| teams.iter()).collect();
    // Prefer populated business teams; the bootstrap "current" scope is last.
    teams.sort_by_key(|(key, team)| (key.as_str() == "current",
        team.get("agents").and_then(Value::as_object).is_none_or(|agents| agents.is_empty())));
    teams.into_iter().map(|(key, _)| Some(key.as_str()))
        .chain(std::iter::once(None)).find_map(|team| {
            let directory = directory(&workspace, team).ok()?;
            directory.endpoint("leader").is_ok_and(|leader| matches(&directory, &leader)).then_some(directory)
        })
}

#[derive(Debug, Clone)]
pub(crate) struct AddressError {
    pub code: &'static str,
    pub message: String,
    pub candidates: Vec<Value>,
    pub leader_action: Option<String>,
}
impl AddressError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), candidates: Vec::new(), leader_action: None }
    }
}

pub fn directory(workspace: &Path, team: Option<&str>) -> Result<Directory, String> {
    directory_with_reason(workspace, team).map_err(|error| error.message)
}

pub(crate) fn directory_with_reason(workspace: &Path, team: Option<&str>) -> Result<Directory, AddressError> {
    select_directory(workspace, team, None, false).map(|(directory, _)| directory)
}

pub(crate) fn directory_for_recipient(workspace: &Path, team: Option<&str>, recipient: &str) -> Result<Directory, AddressError> {
    select_directory(workspace, team, Some(recipient), false).map(|(directory, _)| directory)
}

/// Only CLI sends select by live conversation. A unique old mailbox may still
/// be selected when none is live, but must not receive terminal input.
pub(crate) fn cli_directory(workspace: &Path, team: Option<&str>, recipient: &str)
    -> Result<(Directory, bool), AddressError> {
    select_directory(workspace, team, Some(recipient), true)
}

fn matches_selector(requested: &str, key: &str, value: &Value) -> bool {
    crate::state::projection::team_selector_matches(requested, key, value)
        || ["team_id", "team_name", "tmux_session", "team_dir"].iter()
            .any(|name| field(value, name) == Some(requested))
}

fn select_directory(workspace: &Path, team: Option<&str>, recipient: Option<&str>, cli: bool)
    -> Result<(Directory, bool), AddressError> {
    let workspace = crate::model::paths::canonical_run_workspace(workspace)
        .map_err(|e| AddressError::new("internal_runtime_error", e.to_string()))?;
    let snapshot = snapshot(&workspace).map_err(|error| {
        let runtime = crate::model::paths::runtime_dir(&workspace);
        if matches!(runtime.parent().unwrap().try_exists(), Ok(false)) {
            return AddressError::new("workspace_not_found", "No Team Agent workspace found; select one with --workspace <path>.");
        }
        let filename = crate::state::persist::RUNTIME_STATE_FILENAME;
        if [runtime.join(filename), runtime.with_file_name(filename)].iter()
            .all(|path| matches!(path.try_exists(), Ok(false))) {
            return AddressError::new("state_not_found", "No runtime state found; select an initialized workspace with --workspace <path>.");
        }
        AddressError::new("internal_runtime_error", error)
    })?;
    let Some(teams) = snapshot
        .get("teams")
        .and_then(Value::as_object)
        .filter(|teams| !teams.is_empty())
    else {
        if let Some(requested) = team {
            let matches = matches_selector(
                requested, field(&snapshot, "team_key").or_else(|| field(&snapshot, "active_team_key")).unwrap_or(""), &snapshot,
            );
            if !matches {
                return Err(AddressError::new("team_key_not_found", format!("unknown team: {requested}")));
            }
        }
        let derived = crate::state::projection::team_state_key(&snapshot);
        let canonical = field(&snapshot, "active_team_key")
            .or_else(|| (derived != "current").then_some(derived.as_str()))
            .or_else(|| field(&snapshot, "team_id"))
            .or_else(|| field(&snapshot, "team_name"))
            .or(team).map(str::to_string);
        return Ok((Directory { workspace, team: canonical, state: snapshot }, false));
    };
    let count_leaders = cli && team.is_none() && recipient == Some("leader") && teams.len() > 1;
    let leaders = if count_leaders {
        crate::leader::addressing::live(&workspace, &snapshot)
    } else {
        Vec::new()
    };
    if leaders.len() > 1 {
        let mut error = AddressError::new("name_ambiguous",
            format!("{} live leaders in {}", leaders.len(), workspace.display()));
        error.candidates = leaders.iter().map(|leader| leader.candidate(&workspace)).collect();
        error.leader_action = Some(crate::leader::addressing::lines(&workspace, &leaders, None).join("\n"));
        return Err(error);
    }
    let team = team.or_else(|| leaders.first().map(|leader| leader.team.as_str()));
    // active_team_key is a projection pointer, not caller authority. Inbox and
    // send share the same alive-team predicate as the read-only status gate.
    let alive: Vec<_> = teams.iter().filter(|(_, state)| {
        team.is_none() && crate::state::projection::team_is_alive_candidate(state)
    }).collect();
    // Bare operator recipients are resolved by the current roster, not by a
    // stale launch/default team. Explicit scopes (including worker seats) are
    // never widened, and leader/broadcast still require unambiguous team scope.
    let matching: Vec<_> = alive.iter().filter(|(_, state)| {
        team.is_none() && recipient.is_some_and(|id| id != "leader" && id != "*"
            && state.get("agents").and_then(|agents| agents.get(id)).is_some())
    }).collect();
    if matching.len() > 1 {
        let mut error = AddressError::new("name_ambiguous", "recipient exists in multiple active teams; use <team>/<agent>");
        error.candidates = matching.iter().map(|(key, _)| json!({"team_key":key,"advisory":true})).collect();
        return Err(error);
    }
    let team = team.or_else(|| matching.first().map(|(key, _)| key.as_str()));
    if team.is_none() && alive.len() > 1 {
        let mut error = AddressError::new("name_ambiguous",
            "workspace has multiple alive teams; pass --team <key> to choose one");
        error.candidates = alive.iter().map(|(key, _)| json!({"team_key":key,"advisory":true})).collect();
        return Err(error);
    }
    // A stale default pointer cannot make the sole remaining team ambiguous.
    // Explicit selectors and genuinely multi-team workspaces still fail closed.
    let requested = team.or_else(|| field(&snapshot, "active_team_key")
        .filter(|active| teams.iter().any(|(key, value)| matches_selector(active, key, value))));
    // Canonical keys are authoritative, even when a sibling reuses one as an alias.
    let matches: Vec<_> = match requested.and_then(|key| teams.get_key_value(key)) {
        Some(exact) => vec![exact],
        None => teams.iter()
            .filter(|(key, value)| requested.map_or(teams.len() == 1, |requested| matches_selector(requested, key, value)))
            .collect(),
    };
    if matches.len() != 1 {
        let code = if matches.is_empty() && requested.is_some() { "team_key_not_found" } else { "name_ambiguous" };
        let mut error = AddressError::new(code, format!(
            "team selection is unknown or ambiguous: {}", requested.unwrap_or("(none)")
        ));
        error.candidates = teams.keys().filter(|key| matches.is_empty() || matches.iter().any(|(candidate, _)| *candidate == *key))
            .map(|key| json!({"team_key":key,"advisory":true})).collect();
        return Err(error);
    }
    let (key, selected) = matches[0];
    let mut state = selected.clone();
    if let Some(object) = state.as_object_mut() {
        for name in ["tmux_socket", "tmux_endpoint", "leader", "leader_receiver"] {
            if matches!(name, "leader" | "leader_receiver")
                && teams.len() > 1
                && field(&snapshot, "active_team_key") != Some(key.as_str())
            {
                continue;
            }
            if !object.contains_key(name) {
                if let Some(value) = snapshot.get(name) {
                    object.insert(name.into(), value.clone());
                }
            }
        }
    }
    Ok((Directory {
        workspace,
        team: Some(key.clone()),
        state,
    }, count_leaders && leaders.is_empty()))
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

#[cfg(unix)]
fn native_recipient(info: &Value) -> bool {
    crate::contract_runtime::framework::is_contract(info)
        || field(info, "provider").is_some_and(crate::contract_runtime::registry::recognizes)
}

impl Directory {
    fn recipient(&self, agent: &str) -> Result<&Value, String> {
        if agent == "leader" {
            self.state.get("leader_receiver").or_else(|| self.state.get("leader"))
        } else {
            self.state
                .get("agents")
                .and_then(|agents| agents.get(agent))
        }
        .ok_or_else(|| format!("unknown recipient: {agent}"))
    }

    #[cfg(unix)]
    pub(crate) fn native_seat(
        &self,
        agent: &str,
    ) -> Result<
        Option<(
            crate::contract_runtime::backend::Binding,
            team_agent_contract::orchestration::store::SeatRecord,
        )>,
        String,
    > {
        use team_agent_contract::{contract::types::SeatId, orchestration::store::SeatStatus};
        if agent == "leader" || !native_recipient(self.recipient(agent)?) { return Ok(None); }
        let team = self.team.as_deref().ok_or("native recipient has no team scope")?;
        let backend = match crate::contract_runtime::backend::Backend::open_readonly(&self.workspace, team) {
            Ok(backend) => backend,
            Err(error) => {
                if matches!(&error, crate::contract_runtime::backend::BackendError::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
                    && self.verified_legacy_recipient(agent, team)
                { return Ok(None); }
                return Err(crate::contract_runtime::backend::observation_error(team, agent, &error));
            }
        };
        let id = SeatId::new(agent).map_err(|e| e.to_string())?;
        let seat = match backend.store.seat(&id).map_err(|e| e.to_string())? {
            Some(seat) => seat,
            None if self.verified_legacy_recipient(agent, team) => return Ok(None),
            None => return Err("native recipient missing".into()),
        };
        seat.physical_target().map_err(|e| e.to_string())?;
        // Committed native seats can remain Starting; Ready is not a commit flag.
        if !matches!(seat.status, SeatStatus::Starting | SeatStatus::Ready)
            || backend.store.leased(&id).map_err(|e| e.to_string())?
            || backend.store.unfinished().map_err(|e| e.to_string())?.iter()
                .any(|operation| crate::contract_runtime::backend::involves_seat(operation, &id)) {
            return Err("recipient_not_running: native lifecycle not settled".into());
        }
        Ok(Some((backend.binding, seat)))
    }

    // Legacy provider names remain usable after recovery, but a bare snapshot
    // is never authority to route a native leaf to an arbitrary pane.
    #[cfg(unix)]
    fn verified_legacy_recipient(&self, agent: &str, team: &str) -> bool {
        let Ok(info) = self.recipient(agent) else { return false; };
        if crate::contract_runtime::framework::is_contract(info) || field(info, "status") != Some("running") {
            return false;
        }
        let session = crate::compiler::default_session_name(&self.workspace, team);
        if field(&self.state, "session_name") != Some(session.as_str()) { return false; }
        let Some(pid) = info.get("pane_pid").and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 1) else { return false; };
        if !matches!(crate::platform::process::pid_liveness(pid), Ok(crate::platform::process::ProcessLiveness::Live)) {
            return false;
        }
        let Ok(endpoint) = self.snapshot_endpoint(agent, info) else { return false; };
        let transport = crate::transport_factory::bounded_endpoint_transport(
            &endpoint.socket, Instant::now() + Duration::from_secs(2),
        );
        let Ok(panes) = transport.list_targets() else { return false; };
        if !panes.iter().any(|pane| pane.pane_id.as_str() == endpoint.pane_id
            && pane.pane_pid == Some(pid) && pane.session.as_str() == session
            && pane.window_name.as_ref().is_some_and(|window| window.as_str() == field(info, "window").unwrap_or(agent)))
        { return false; }
        transport.session_owner(&crate::transport::SessionName::new(session)).ok().flatten()
            .is_some_and(|owner| owner.team == team
                && Path::new(&owner.workspace).canonicalize().is_ok_and(|owned|
                    self.workspace.canonicalize().is_ok_and(|workspace| owned == workspace)))
    }

    #[cfg(unix)]
    pub(crate) fn requires_structured(&self, agent: &str) -> bool {
        crate::structured::managed(crate::structured::row(&self.state, agent))
            || agent == "leader" && self.state["team_owner"].get("nested_worker").is_some()
    }

    fn verify_endpoint(&self, agent: &str, expected: &Endpoint, deadline: Instant) -> Result<(), String> {
        self.verify_endpoint_with_client(agent, expected, deadline, &mut None)
    }

    fn verify_endpoint_with_client(&self, agent: &str, expected: &Endpoint, deadline: Instant, tmux_client: &mut Option<PathBuf>) -> Result<(), String> {
        let current = self.endpoint(agent)?;
        if current.socket != expected.socket || current.pane_id != expected.pane_id || current.dialect != expected.dialect {
            return Err("identity_mismatch: recipient address changed".into());
        }
        if agent == "leader" {
            // Re-read the binding and worker ownership after acquiring the input lock.
            // A missing legacy nonce is allowed; a recorded pane lifetime is not optional.
            let latest = directory(&self.workspace, self.team.as_deref())?;
            let address = latest.endpoint(agent)?;
            if !crate::topology::same_endpoint(&address.socket, &expected.socket)
                || address.pane_id != expected.pane_id
                || address.dialect != expected.dialect
                || is_claude(latest.recipient(agent)?, &address)
                    != is_claude(self.recipient(agent)?, expected)
            {
                return Err("leader_identity_mismatch: recipient address changed".into());
            }
            let transport = crate::transport_factory::bounded_endpoint_transport(&expected.socket, deadline);
            let observed = transport.list_targets().map_err(|error| error.to_string())?
                .into_iter().find(|pane| pane.pane_id.as_str() == expected.pane_id)
                .ok_or("leader_identity_unavailable: registered pane is not live")?;
            if let Some(error) = crate::topology::leader_pane_identity_error(latest.recipient(agent)?, &observed) {
                return Err(error.into());
            }
            if let Some(worker) = crate::topology::active_worker_on_endpoint(&latest.state, &expected.socket, &observed) {
                return Err(format!("leader_identity_worker_collision: registered pane belongs to active worker {worker}"));
            }
            // A pre-upgrade receiver can lack every channel field. Check the
            // actual pane across teams before either L6 or a physical submit.
            #[cfg(unix)]
            if crate::structured::nested::worker_on_endpoint(
                &snapshot(&self.workspace)?,
                &expected.socket,
                &observed,
            )
            .is_some()
            {
                return Err("leader_identity_mismatch: structured worker requires a verified return channel".into());
            }
        }
        #[cfg(unix)]
        if let Some((binding, seat)) = self.native_seat(agent)? {
            let client = match tmux_client {
                Some(path) => path,
                None => tmux_client.insert(crate::contract_runtime::backend::current_tmux().map_err(|e| e.to_string())?),
            };
            crate::contract_runtime::backend::validate_delivery_target_with(&binding, &seat, deadline.saturating_duration_since(Instant::now()), client.clone())
                .map_err(|e| format!("identity_mismatch: {e}"))?;
        }
        Ok(())
    }

    // Verifies only the retained GUI launch, not a delivery endpoint. The
    // caller has matched the shutdown owner to the original RPC target.
    #[cfg(unix)]
    pub(crate) fn verify_retained_pi_frontend(&self, socket: &str, pane: &str, pid: u32, deadline: Instant) -> Result<(), String> {
        let owner = &self.state["team_owner"];
        let observed = crate::transport_factory::bounded_endpoint_transport(socket, deadline)
            .list_targets().map_err(|error| error.to_string())?.into_iter()
            .find(|target| target.pane_id.as_str() == pane).ok_or("leader pane unavailable")?;
        if !crate::topology::live_leader_anchor(owner, socket, &observed)
            || crate::topology::active_worker_on_endpoint(&self.state, socket, &observed).is_some()
            || field(owner, "binding_nonce").is_some_and(|nonce|
                observed.leader_env.get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                    .map(String::as_str) != Some(nonce))
        {
            return Err("retained leader identity mismatch".into());
        }
        let identity = pane_identity(socket, pane, deadline)?;
        verify_identity(socket, pane, &identity, Some(pid), deadline)
    }

    #[cfg(unix)]
    pub(crate) fn verify_pi_rpc(&self, agent: &str, pid: u32, deadline: Instant) -> Result<(), String> {
        let endpoint = self.endpoint(agent)?;
        self.verify_endpoint(agent, &endpoint, deadline)?;
        let observed = pane_identity(&endpoint.socket, &endpoint.pane_id, deadline)?;
        verify_identity(&endpoint.socket, &endpoint.pane_id, &observed, Some(pid), deadline)
    }

    pub(crate) fn recovery_action(&self, agent: &str, error: &str) -> Option<String> {
        if agent == "leader" && error.starts_with("leader_identity_") {
            if error.starts_with("leader_identity_self_collision:") {
                return Some("stored in your inbox; this is your own terminal".into());
            }
            return Some(format!("team-agent claim-leader --workspace {}{}",
                crate::cli::shell_quote(&self.workspace.to_string_lossy()),
                self.team.as_deref().map(|team| format!(" --team {}", crate::cli::shell_quote(team))).unwrap_or_default()));
        }
        #[cfg(unix)]
        if error.starts_with("native_authority_missing:") {
            return self.team.as_deref().map(|team|
                crate::contract_runtime::backend::authority_recovery_action(&self.workspace, team, agent));
        }
        #[cfg(not(unix))]
        let _ = (agent, error);
        None
    }

    pub fn endpoint(&self, agent: &str) -> Result<Endpoint, String> {
        self.resolved_endpoint(agent).map(|(endpoint, _legacy)| endpoint)
    }

    fn resolved_endpoint(&self, agent: &str) -> Result<(Endpoint, bool), String> {
        let info = self.recipient(agent)?;
        if agent != "leader" && info.get("explicit_stop").and_then(Value::as_bool) == Some(true) {
            return Err(format!("recipient_not_running: {agent}"));
        }
        #[cfg(unix)]
        if let Some((_binding, seat)) = self.native_seat(agent)? {
            return Ok((Endpoint { agent: agent.into(), socket: seat.endpoint, pane_id: seat.pane,
                dialect: endpoint_dialect(Some(seat.provider.as_str()), None) }, false));
        }
        if agent != "leader" && field(info, "status") != Some("running") {
            return Err(format!("recipient_not_running: {agent}"));
        }
        self.snapshot_endpoint(agent, info).map(|endpoint| (endpoint, true))
    }

    fn snapshot_endpoint(&self, agent: &str, info: &Value) -> Result<Endpoint, String> {
        let pane_id = field(info, "pane_id").or_else(|| field(info, "native_pane"))
            .ok_or_else(|| format!("{agent} has no tmux pane"))?;
        let socket = field(info, "native_endpoint").map(str::to_string)
            .or_else(|| crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(info)).map(|(socket, _)| socket))
            .or_else(|| crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(&self.state)).map(|(socket, _)| socket))
            .unwrap_or_else(|| crate::tmux_backend::socket_name_for_workspace(&self.workspace));
        Ok(Endpoint {
            agent: agent.to_string(),
            socket,
            pane_id: pane_id.to_string(),
            dialect: endpoint_dialect(field(info, "provider"), field(info, "dialect")),
        })
    }

    /// Check the selected physical identity while holding only its input lock.
    /// Execute normal addressing/identity/composer guards without committing or submitting input.
    pub(crate) fn probe(&self, agent: &str, deadline: Instant) -> Result<Endpoint, String> {
        let endpoint = self.endpoint(agent)?;
        #[cfg(unix)]
        if self.requires_structured(agent) {
            crate::pi_rpc::probe(&self.workspace, self.team.as_deref().ok_or("pi_rpc: team missing")?, agent)?;
            return Ok(endpoint);
        }
        let mut client = None;
        self.verify_endpoint_with_client(agent, &endpoint, deadline, &mut client)?;
        if agent != "leader" {
            let observed = pane_identity(&endpoint.socket, &endpoint.pane_id, deadline)?;
            let _input = input_lock(&observed, &endpoint.pane_id, deadline)?;
            let pid = self.recipient(agent)?.get("pane_pid").and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok());
            verify_identity(&endpoint.socket, &endpoint.pane_id, &observed, pid, deadline)?;
            let mode = native_output(tmux(&endpoint.socket).args(["display-message", "-p", "-t", &endpoint.pane_id, "#{pane_in_mode}"]), deadline)?;
            if !mode.success || mode.stdout.trim() != "0" {
                return Err("input_not_ready: pane is in copy/edit mode".into());
            }
            if is_claude(self.recipient(agent)?, &endpoint) {
                wait_for_draft(&endpoint.socket, &endpoint.pane_id, deadline)?;
            } else {
                guard_non_composer(&endpoint.socket, &endpoint.pane_id, false, deadline)?;
            }
            self.verify_endpoint_with_client(agent, &endpoint, deadline, &mut client)?;
        }
        Ok(endpoint)
    }

    pub fn send(&self, agent: &str, text: &str) -> Result<Value, String> {
        self.send_with_framing(agent, text, Framing::Framed, None, || Ok(()), None)
    }

    pub(crate) fn send_with_framing(&self, agent: &str, text: &str, framing: Framing,
        stored: Option<(&crate::inbox_store::StoredRecord, &str, &str, Option<&str>)>, submitted: impl FnOnce() -> Result<(), String>, capture: Option<&mut Option<followup::Target>>,
    ) -> Result<Value, String> {
        if agent == "leader" && stored.is_some() && crate::state::node_owner::is_node(&self.state["leader_receiver"]) {
            return Ok(json!({"ok":true,"status":"stored","live":false}));
        }
        #[cfg(unix)]
        if self.requires_structured(agent) {
            return Err("pi_rpc requires a stored record reference".into());
        }
        #[cfg(unix)]
        let _lifecycle = if agent != "leader" && native_recipient(self.recipient(agent)?) {
            let id = crate::model::ids::AgentId::new(agent);
            Some(crate::lifecycle::lock::acquire_seat_delivery_lock(crate::lifecycle::lock::LifecycleLockRequest {
                workspace: &self.workspace, operation: "native-send", team: self.team.as_deref(), agent_id: Some(&id),
            }).map_err(|e| format!("recipient_lifecycle_busy: {e}"))?)
        } else { None };
        let (endpoint, legacy) = self.resolved_endpoint(agent)?;
        #[cfg(unix)]
        let mut rebound = None;
        #[cfg(unix)]
        let pi = if legacy && (endpoint.dialect == "pi" || pi_pane::is_pi(self.recipient(agent)?)) {
            if agent == "leader" && leader_target_is_sender(&endpoint,
                crate::tmux_backend::socket_name_from_tmux_env().as_deref(),
                std::env::var("TMUX_PANE").ok().as_deref()) {
                return Err("leader_identity_self_collision: target is the sender's own pane".into());
            }
            // During initial launch even the foreground process name can still
            // be the wrapper. Wait for this generation before classifying it.
            let row = self.recipient(agent)?;
            let worker = agent != "leader" && framing == Framing::Framed;
            let generation = field(row, "pi_editor_generation").filter(|s| !s.trim().is_empty());
            if let Some(expected) = generation.filter(|_| worker) {
                let team = self.team.as_deref().ok_or("target_not_ready")?;
                let ready = crate::lifecycle::launch::pi_mcp::pi_runtime_root(&self.workspace, team, agent)
                    .join("editor-submit-ready");
                wait_for_pi_editor(&ready, expected, &endpoint, Instant::now() + Duration::from_secs(60))?;
            }
            let deadline = Instant::now() + Duration::from_secs(8);
            let pi = pi_pane::PiPane::settled(&endpoint, deadline, &row["pi_occupant"])?;
            if worker && !pi.rpc && generation.is_none() {
                return Err("target_not_ready: restart this Pi worker to enable editor readiness".into());
            }
            if pi.bind(self, &endpoint, None)? {
                rebound = Some(directory(&self.workspace, self.team.as_deref())?);
            }
            let d = rebound.as_ref().unwrap_or(self);
            if pi.rpc {
                let (record, ..) = stored.filter(|_| framing == Framing::Framed)
                    .ok_or("Pi RPC requires a stored framed inbox record")?;
                let delivery = pi_frame::send(d, &endpoint, &pi, record, text)?;
                submitted().map_err(|e| format!("uncertain: submission receipt failed: {e}; do not replay"))?;
                return Ok(delivery);
            }
            pi.verify_bound(d, &endpoint, deadline)?;
            Some(pi)
        } else { None };
        #[cfg(unix)]
        let bound = rebound.as_ref().unwrap_or(self);
        #[cfg(not(unix))]
        let bound = self;
        let info = bound.recipient(agent)?;
        let target = if !legacy {
            DirectTarget::Native
        } else if is_claude(info, &endpoint) {
            DirectTarget::LegacyClaude
        } else {
            DirectTarget::Legacy
        };
        // The native business executor adds a prompt/token and tracks acceptance.
        // Bare input uses the same guarded, ownership-checked actuator as legacy seats.
        #[cfg(unix)]
        if target == DirectTarget::Native && framing == Framing::Framed {
            if let Some((record, sender, content, task)) = stored {
                let id = record.record["message_id"].as_str().ok_or("missing message ID")?;
                let native = || -> Result<Value, String> {
                    let deadline = Instant::now() + Duration::from_secs(60);
                    let tmux_client = crate::contract_runtime::backend::current_tmux().map_err(|e| e.to_string())?;
                    let observed = pane_identity_with(tmux_client_command(&tmux_client, &endpoint.socket), &endpoint.pane_id, deadline)
                        .map_err(|e| format!("identity_mismatch: {e}"))?;
                    let _input = input_lock(&observed, &endpoint.pane_id, deadline)?;
                    let (binding, seat) = self.native_seat(agent)?.ok_or("identity_mismatch: native seat changed")?;
                    let (accepted, rendered) = crate::contract_runtime::delivery::send(&binding, &seat, id, sender, content, task, deadline, tmux_client)?;
                    submitted().map_err(|e| format!("uncertain: submission receipt failed: {e}; do not replay"))?;
                    if let Some(capture) = capture.filter(|_| !accepted) {
                        *capture = Some(followup::Target::native(&endpoint, observed, &seat, &rendered, content)?);
                    }
                    Ok(json!({"status":"sent","recipient":agent,"pane_id":seat.pane,"dialect":endpoint.dialect,
                        "delivery":"physical","accepted":accepted.then_some(true),"route":"contract_executor"}))
                };
                return Ok(native().unwrap_or_else(|e| json!({"route":"contract_executor","delivery_error":e})));
            }
        }
        let mut client = None;
        let expected_pid = if agent == "leader" { info.get("pane_pid") }
            else { info.get("pane_pid").or_else(|| info.get("pid")).or_else(|| info.get("native_pid")) };
        let expected_pid = expected_pid.and_then(|value| value.as_u64().or_else(|| value.as_str().and_then(|s| s.parse().ok())))
            .and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 0);
        let (observed, entered_at) = direct_send_checked((&endpoint.socket, &endpoint.pane_id, &endpoint.dialect), text, expected_pid, target, framing, submitted,
            |deadline| {
                if agent == "leader" && leader_target_is_sender(&endpoint,
                    crate::tmux_backend::socket_name_from_tmux_env().as_deref(),
                    std::env::var("TMUX_PANE").ok().as_deref()) {
                    return Err("leader_identity_self_collision: target is the sender's own pane".into());
                }
                bound.verify_endpoint_with_client(agent, &endpoint, deadline, &mut client)?;
                #[cfg(unix)]
                if let Some(pi) = &pi { pi.verify_bound(bound, &endpoint, deadline)?; }
                Ok(())
            }).map_err(|error| {
                if agent == "leader" && ["identity_mismatch", "pane_gone", "recipient_provider_exited"]
                    .iter().any(|prefix| error.starts_with(prefix)) {
                    format!("leader_identity_mismatch: {error}")
                } else { error }
            })?;
        if let Some(capture) = capture.filter(|_| legacy && framing == Framing::Framed
            && followup::eligible(agent, info)) {
            *capture = Some(followup::Target::at_submit(&endpoint, info, observed, expected_pid, entered_at));
        }
        Ok(json!({"status":"sent","recipient":endpoint.agent,"pane_id":endpoint.pane_id,
            "dialect":endpoint.dialect,"delivery":"physical","accepted":null}))
    }

    pub fn agents(&self) -> Vec<String> {
        self.state
            .get("agents")
            .and_then(Value::as_object)
            .map(|agents| agents.keys().cloned().collect())
            .unwrap_or_default()
    }
}

pub(crate) fn leader_target_is_sender(
    target: &Endpoint,
    sender_socket: Option<&str>,
    sender_pane: Option<&str>,
) -> bool {
    sender_pane == Some(target.pane_id.as_str())
        && sender_socket.is_some_and(|socket| crate::topology::same_endpoint(socket, &target.socket))
}

fn wait_for_pi_editor(path: &Path, generation: &str, endpoint: &Endpoint, deadline: Instant) -> Result<(), String> {
    let start = Instant::now();
    let mut health_after = Duration::from_secs(2);
    let mut pause = Duration::from_millis(25);
    while Instant::now() < deadline {
        match std::fs::read(path) {
            Ok(bytes) if bytes == generation.as_bytes() => return Ok(()),
            Ok(_) => {} // Previous incarnation.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
        // The shell can outlive a crashed Pi. Its tmux option records the exit.
        // No hot probe; at most four display-message calls (2, 6, 14, 30s).
        if start.elapsed() >= health_after {
            pane_identity(&endpoint.socket, &endpoint.pane_id, deadline)?;
            health_after = health_after * 2 + Duration::from_secs(2);
        }
        std::thread::sleep(pause.min(deadline.saturating_duration_since(Instant::now())));
        pause = (pause * 2).min(Duration::from_millis(500));
    }
    Err("target_not_ready".into())
}

fn canonical_dialect(name: &str) -> String {
    let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "claude" | "claude_code" | "claudecode" | "claude_tui" => "claude".into(),
        "pi" | "pi_tui" => "pi".into(),
        "cursor" | "cursor_agent" | "agent" => "cursor".into(),
        "codex" | "codex_cli" | "codex_tui" => "codex".into(),
        "grok" | "grok_build" => "grok".into(),
        "agy" | "agy_tui" => "agy".into(),
        "double_enter" => "double-enter".into(),
        "cursor_double_enter" => "cursor-double-enter".into(),
        _ => name.trim().to_string(),
    }
}

// A key-count override does not change which editor owns the pane.
fn is_claude(info: &Value, endpoint: &Endpoint) -> bool {
    // Unattributed external leaders borrow only Claude's paste/Enter timing.
    if endpoint.agent == "leader" && info["provider_attribution"] == "generic_external_cli" {
        return false;
    }
    endpoint.dialect == "claude"
        || field(info, "provider").is_some_and(|p| canonical_dialect(p) == "claude")
}

fn endpoint_dialect(provider: Option<&str>, configured: Option<&str>) -> String {
    let provider = canonical_dialect(provider.unwrap_or("enter"));
    match configured.map(canonical_dialect).as_deref() {
        // A key-count override must not discard Cursor's native paste floor. The resolved
        // dialect is self-contained, so `locate` -> raw `send` preserves the same sequence.
        Some("double-enter") if provider == "cursor" => "cursor-double-enter".into(),
        Some("enter") | None => provider,
        Some(dialect) => dialect.to_string(),
    }
}

fn submit_sequence(dialect: &str) -> (Duration, usize) {
    // Keep the legacy tmux executor's ordering: completed paste -> native floor -> Enter.
    // Cursor's in-tree interaction profile and ac30977b's Claude profile specify 100ms,
    // one Enter, and retry-never. The approved direct-actuator map intentionally uses
    // Pi/Codex=0 and Grok=150ms; Grok's contract uses 150ms for *queue flush*, not its
    // 100ms paste floor. Do not copy receipt/queue keys or claim these maps are identical.
    match canonical_dialect(dialect).as_str() {
        "claude" | "agy" | "cursor" => (Duration::from_millis(100), 1),
        "grok" => (Duration::from_millis(150), 1),
        "cursor-double-enter" => (Duration::from_millis(100), 2),
        "double-enter" => (Duration::ZERO, 2),
        _ => (Duration::ZERO, 1),
    }
}

fn tmux(socket: &str) -> Command {
    tmux_client_command(Path::new("tmux"), socket)
}

fn tmux_client_command(client: &Path, socket: &str) -> Command {
    let mut command = Command::new(client);
    if socket != "default" && !socket.is_empty() {
        command
            .arg(if socket.contains('/') { "-S" } else { "-L" })
            .arg(socket);
    }
    command
}

fn check_output(output: std::process::Output) -> Result<(), String> {
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "tmux delivery failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn raw_display(socket: &str, pane: &str, field: &str, deadline: Instant) -> Result<String, String> {
    let mut client = tmux(socket);
    if socket.is_empty() || socket == "default" {
        // Explicitly select the default server, never the caller's TMUX socket.
        client.args(["-L", "default"]);
    }
    let output = native_output(
        client.args(["display-message", "-p", "-t", pane, field]),
        deadline,
    )?;
    if !output.success {
        return Err("pane_gone: tmux display-message failed".into());
    }
    Ok(output.stdout.trim().to_owned())
}

// Provider exit is advisory for raw input, not part of the physical lock key.
fn raw_identity(socket: &str, pane: &str, deadline: Instant) -> Result<(String, bool), String> {
    let mut identity = raw_display(
        socket,
        pane,
        &format!(
            "#{{pane_dead}}|#{{pane_pid}}|#{{pid}}|#{{socket_path}}|#{{{}}}",
            crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION
        ),
        deadline,
    )?;
    let exit = identity
        .splitn(5, '|')
        .nth(4)
        .filter(|status| status.trim().parse::<i32>().is_ok())
        .map(str::len);
    if let Some(len) = exit {
        identity.truncate(identity.len() - len);
    }
    Ok((checked_pane_identity(identity)?, exit.is_some()))
}

fn stage_raw(socket: &str, buffer: &str, text: &str, dialect: &str) -> bool {
    let Ok(mut child) = tmux(socket)
        .args(["load-buffer", "-b", buffer, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child.stdin.take().is_some_and(|mut stdin| {
        stdin.write_all(text.as_bytes()).is_ok()
            && (dialect != "codex" || stdin.write_all(b"\n").is_ok())
    });
    child.wait().is_ok_and(|status| status.success()) && written
}

fn type_raw(socket: &str, pane: &str, mut text: &str) -> Result<(), String> {
    while !text.is_empty() {
        let (chunk, rest) = text.split_at(text.floor_char_boundary(16 * 1024));
        tmux(socket)
            .args(["send-keys", "-t", pane, "-l", "--", chunk])
            .output()
            .map_err(|e| e.to_string())
            .and_then(check_output)
            .map_err(|e| format!("uncertain: literal input was issued: {e}; do not replay"))?;
        text = rest;
    }
    Ok(())
}

fn raw_input(
    socket: &str,
    pane: &str,
    dialect: &str,
    text: &str,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<&'static str, String> {
    static NEXT_RAW_BUFFER: AtomicU64 = AtomicU64::new(0);
    let buffer = format!(
        "team-agent-raw-{}-{}",
        std::process::id(),
        NEXT_RAW_BUFFER.fetch_add(1, Ordering::Relaxed)
    );
    let staged = stage_raw(socket, &buffer, text, dialect);
    let discard = || {
        let _ = tmux(socket).args(["delete-buffer", "-b", &buffer]).output();
    };
    if let Err(error) = check() {
        discard();
        return Err(error);
    }
    if !staged {
        discard();
        type_raw(socket, pane, text)?;
        return Ok("typed");
    }
    // Once paste was issued we cannot prove that a failed command wrote nothing.
    if let Err(error) = tmux(socket)
        .args(["paste-buffer", "-p", "-r", "-d", "-b", &buffer, "-t", pane])
        .output()
        .map_err(|e| e.to_string())
        .and_then(check_output)
    {
        discard();
        return Err(format!(
            "uncertain: paste was issued: {error}; do not replay"
        ));
    }
    Ok("paste")
}

fn raw_enter(socket: &str, pane: &str, count: usize, deadline: Instant) -> Result<(), String> {
    let mut command = tmux(socket);
    command.args(["send-keys", "-t", pane, "Enter"]);
    if count == 2 {
        command.args([";", "send-keys", "-t", pane, "Enter"]);
    }
    native_output(&command, deadline)
        .and_then(|output| output.success.then_some(()).ok_or(output.stderr))
        .map_err(|e| format!("uncertain: submit was issued: {e}; do not replay"))
}

fn raw_extra_enter(
    socket: &str,
    pane: &str,
    dialect: &str,
    text: &str,
    verify: impl FnOnce(Instant) -> Result<(), String>,
) -> Result<bool, String> {
    if !matches!(dialect, "claude" | "pi" | "codex" | "cursor" | "grok") {
        return Ok(false);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    std::thread::sleep(Duration::from_millis(300));
    let frame = native_output(
        tmux(socket).args(["capture-pane", "-p", "-t", pane]),
        deadline,
    );
    if !frame.is_ok_and(|frame| {
        frame.success
            && reject_non_composer(&frame.stdout).is_ok()
            && followup::raw_input_matches(dialect, &frame.stdout, text)
    }) || Instant::now() >= deadline
    {
        return Ok(false);
    }
    let identity = verify(deadline);
    if Instant::now() >= deadline {
        return Ok(false);
    }
    identity.map_err(|e| format!("uncertain: after submit: {e}; do not replay"))?;
    raw_enter(socket, pane, 1, deadline)?;
    Ok(true)
}

/// CLI-only physical delivery. No workspace lookup, owner check or durable receipt.
pub(crate) fn send_raw(
    socket: &str,
    target: &str,
    dialect: Option<&str>,
    text: &str,
    detail: bool,
) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let concrete = |pane: &str| {
        pane.strip_prefix('%')
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    };
    let resolved;
    let pane = if concrete(target) {
        target
    } else {
        resolved = raw_display(socket, target, "#{pane_id}", deadline)?;
        if !concrete(&resolved) {
            return Err("pane_gone: tmux did not resolve a concrete pane id".into());
        }
        &resolved
    };
    let (observed, mut exited) = raw_identity(socket, pane, deadline)?;
    let socket = if socket.is_empty() || socket == "default" {
        observed
            .split('|')
            .nth(3)
            .filter(|path| !path.is_empty())
            .ok_or("pane_gone: missing tmux socket path")?
    } else {
        socket
    };
    let _input = input_lock(&observed, pane, deadline).map_err(|error| {
        error
            .trim_end_matches("; message is safe in inbox")
            .to_owned()
    })?;
    let mut verify = |deadline| {
        if !exited {
            match verify_identity(socket, pane, &observed, None, deadline) {
                Err(error) if error == "recipient_provider_exited" => exited = true,
                result => return result,
            }
        }
        if raw_identity(socket, pane, deadline)?.0 != observed {
            return Err("identity_mismatch: pane changed".into());
        }
        Ok(())
    };
    verify(deadline)?;
    let dialect = match dialect {
        Some(name) => canonical_dialect(name),
        None => {
            use crate::model::enums::Provider;
            let command = raw_display(socket, pane, "#{pane_current_command}", deadline)?;
            match crate::leader::attribute_command_provider(&command) {
                Some(Provider::Claude) => "claude",
                Some(Provider::Codex) => "codex",
                Some(Provider::Pi) => "pi",
                Some(Provider::Grok) => "grok",
                Some(Provider::Agy) => "agy",
                // Cursor is a direct dialect, not a leader Provider variant.
                _ if canonical_dialect(&command) == "cursor" => "cursor",
                _ => "enter",
            }
            .to_owned()
        }
    };
    let claude = dialect == "claude";
    guard_non_composer(socket, pane, claude, deadline)?;
    let mut warnings = Vec::new();
    let neutralized;
    let text = if text.contains('\x1b') {
        warnings.push("control_bytes_neutralized");
        neutralized = text.replace('\x1b', "␛");
        &neutralized
    } else {
        text
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut check = || {
        verify(deadline)?;
        let mode_deadline = deadline.min(Instant::now() + Duration::from_secs(1));
        let _ = cancel_copy_mode(socket, pane, mode_deadline);
        guard_non_composer(socket, pane, claude, deadline)
    };
    let submit = raw_input(socket, pane, &dialect, text, &mut check)?;
    let (floor, count) = submit_sequence(&dialect);
    std::thread::sleep(floor);
    check().map_err(|error| {
        format!("uncertain: after {submit}: {error}; no Enter issued; do not replay")
    })?;
    raw_enter(socket, pane, count, deadline)?;
    let extra_enter = raw_extra_enter(socket, pane, &dialect, text, verify)?;

    let mut receipt = json!({"ok":true, "status":"sent", "pane_id":pane});
    if exited {
        warnings.push("provider_exited");
    }
    if !warnings.is_empty() {
        receipt["warnings"] = json!(warnings);
    }
    if detail {
        receipt["delivery"] = json!("physical");
        receipt["accepted"] = Value::Null;
        receipt["dialect"] = json!(dialect);
        receipt["submit"] = json!(submit);
        receipt["extra_enter"] = json!(extra_enter);
    }
    Ok(receipt)
}

fn direct_send_checked(
    (socket, pane_id, dialect): (&str, &str, &str),
    text: &str,
    expected_pid: Option<u32>,
    target: DirectTarget,
    framing: Framing,
    submitted: impl FnOnce() -> Result<(), String>,
    mut verify_owner: impl FnMut(Instant) -> Result<(), String>,
) -> Result<(String, i64), String> {
    if !pane_id
        .strip_prefix('%')
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("a concrete tmux pane id (%N) is required".into());
    }
    if text.is_empty() {
        return Err("message must not be empty".into());
    }
    // Never allow payload bytes to terminate bracketed paste and inject a submit key.
    if text.contains('\x1b') || text.contains('\0') {
        return Err("message must not contain ESC or NUL bytes".into());
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let observed = pane_identity(socket, pane_id, deadline)?;
    let _input_lock = input_lock(&observed, pane_id, deadline)?;
    verify_identity(socket, pane_id, &observed, expected_pid, deadline)?;
    verify_owner(deadline)?;
    let claude = match target {
        DirectTarget::LegacyClaude => true,
        DirectTarget::Legacy => false,
        DirectTarget::Native | DirectTarget::Unmanaged => canonical_dialect(dialect) == "claude",
    };
    if framing == Framing::Bare {
        validate_bare_dialect(dialect)?;
        // Release tmux's overlay, not the provider's draft or native input.
        cancel_copy_mode(socket, pane_id, deadline)?;
        guard_bare_composer(socket, pane_id, dialect, None, deadline)?;
    } else if target != DirectTarget::Unmanaged && claude {
        wait_for_draft(socket, pane_id, deadline)?;
    } else {
        guard_non_composer(socket, pane_id, claude, deadline)?;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    static NEXT_BUFFER: AtomicU64 = AtomicU64::new(0);
    let buffer = format!(
        "team-agent-direct-{}-{}",
        std::process::id(),
        NEXT_BUFFER.fetch_add(1, Ordering::Relaxed)
    );
    let mut child = tmux(socket)
        .args(["load-buffer", "-b", &buffer, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("tmux: {e}"))?;
    // Terminate Codex's token within the paste so its mentions popup cannot
    // consume Enter or replace a trailing @file/$skill. Other dialects stay verbatim.
    let text = if framing == Framing::Framed && canonical_dialect(dialect) == "codex" {
        format!("{text}\n")
    } else {
        text.to_owned()
    };
    let write_result = child.stdin.take().unwrap().write_all(text.as_bytes());
    let loaded = child.wait_with_output().map_err(|e| e.to_string())?;
    if let Err(error) = write_result {
        let _ = tmux(socket).args(["delete-buffer", "-b", &buffer]).output();
        return Err(error.to_string());
    }
    check_output(loaded)?;
    if let Err(error) = verify_identity(socket, pane_id, &observed, expected_pid, deadline)
        .and_then(|()| verify_owner(deadline))
        .and_then(|()| {
            if framing == Framing::Bare {
                guard_bare_composer(socket, pane_id, dialect, None, deadline)
            } else {
                if cancel_copy_mode(socket, pane_id, deadline)? && target == DirectTarget::Legacy && dialect == "pi" {
                    verify_owner(deadline)?;
                }
                if target == DirectTarget::LegacyClaude {
                    let frame = capture_screen(socket, pane_id, deadline)?;
                    let (_, draft) = claude_input(&frame.stdout, socket, pane_id, deadline, None)?;
                    if !draft.is_empty() {
                        return Err(non_composer(InputSurface::ComposerContainsPaste));
                    }
                    return Ok(());
                }
                guard_non_composer(socket, pane_id, claude, deadline)
            }
        })
    {
        let _ = tmux(socket).args(["delete-buffer", "-b", &buffer]).output();
        return Err(error);
    }
    let mut paste = tmux(socket);
    paste.arg("paste-buffer");
    if framing == Framing::Framed || (target == DirectTarget::Legacy && canonical_dialect(dialect) == "pi") {
        paste.arg("-p");
    }
    let pasted = paste.args(["-r", "-d", "-b", &buffer, "-t", pane_id])
        .output()
        .map_err(|e| e.to_string())
        .and_then(check_output);
    if let Err(error) = pasted {
        let _ = tmux(socket).args(["delete-buffer", "-b", &buffer]).output();
        return Err(format!("uncertain: paste was issued: {error}; do not replay"));
    }
    let (floor, enter_count) = if framing == Framing::Bare { (Duration::from_millis(100), 1) } else { submit_sequence(dialect) };
    if !floor.is_zero() {
        std::thread::sleep(floor);
    }
    verify_identity(socket, pane_id, &observed, expected_pid, deadline)
        .map_err(|error| format!("uncertain: identity changed after paste: {error}; do not replay"))?;
    verify_owner(deadline)
        .map_err(|error| format!("uncertain: ownership changed after paste: {error}; no Enter issued; do not replay"))?;
    if framing == Framing::Framed {
        cancel_copy_mode(socket, pane_id, deadline)
            .map_err(|error| format!("uncertain: mode preparation failed after paste: {error}; no Enter issued; do not replay"))?;
    }
    if framing == Framing::Bare {
        guard_bare_composer(socket, pane_id, dialect, Some(&text), deadline)
    } else if target == DirectTarget::LegacyClaude {
        let paste = (enter_count == 1).then_some(text.as_str());
        capture_screen(socket, pane_id, deadline).and_then(|frame| {
            claude_input(&frame.stdout, socket, pane_id, deadline, paste).map(|_| ())
        })
    } else {
        guard_non_composer(socket, pane_id, claude, deadline)
    }
    .map_err(|error| {
        format!("uncertain: surface changed after paste: {error}; no Enter issued; do not replay")
    })?;
    let mut command = tmux(socket);
    command.args(["send-keys", "-t", pane_id, "Enter"]);
    if enter_count == 2 {
        command.args([";", "send-keys", "-t", pane_id, "Enter"]);
    }
    let entered_at = chrono::Utc::now().timestamp_millis();
    command.output().map_err(|e| e.to_string()).and_then(check_output)
        .map_err(|error| format!("uncertain: submit was issued: {error}; do not replay"))?;
    // The submission receipt/task hint is published before releasing the input
    // lock, so concurrent assignments cannot reverse their attribution order.
    submitted().map_err(|error| format!("uncertain: submission receipt failed: {error}; do not replay"))?;
    Ok((observed, entered_at))
}

fn guard_bare_composer(socket: &str, pane: &str, dialect: &str, expected: Option<&str>, deadline: Instant) -> Result<(), String> {
    use team_agent_contract::providers::{codex, pi};
    let mode = native_output(tmux(socket).args(["display-message", "-p", "-t", pane, "#{pane_in_mode}"]), deadline)?;
    if !mode.success || mode.stdout.trim() != "0" { return Err("bare_composer_refused: pane is in copy mode or unknown".into()); }
    let dialect = canonical_dialect(dialect);
    let frame = capture_screen(socket, pane, deadline)?;
    let (surface, input) = match dialect.as_str() {
        "claude" => {
            let (surface, input) = claude_input(&frame.stdout, socket, pane, deadline, None)?;
            (surface, Some(input))
        }
        "codex" => (codex::interaction::surface(&frame.stdout), codex::interaction::composer_text(&frame.stdout)),
        "pi" => (pi::interaction::surface(&frame.stdout), pi::interaction::composer_text(&frame.stdout)),
        _ => return Err("bare_composer_refused: unsupported dialect".into()),
    };
    let normalize = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let ready = match expected {
        None => surface == InputSurface::ComposerReady && input.as_deref().is_some_and(|input| input.trim().is_empty()),
        Some(expected) => matches!(surface, InputSurface::ComposerReady | InputSurface::ComposerContainsPaste)
            && input.as_deref().is_some_and(|input| normalize(input) == normalize(expected)),
    };
    if ready { Ok(()) } else { Err(format!("bare_composer_refused: {surface:?}; input is not the expected live composer")) }
}

fn native_output(command: &Command, deadline: Instant) -> Result<crate::tmux_backend::CommandOutput, String> {
    let argv: Vec<String> = std::iter::once(command.get_program()).chain(command.get_args())
        .map(|s| s.to_string_lossy().into_owned()).collect();
    let budget = deadline.saturating_duration_since(Instant::now());
    if budget.is_zero() { return Err("native_observation_timeout".into()); }
    crate::tmux_backend::RealCommandRunner.run_with_budget(&argv, budget).map_err(|e| e.to_string())
}

fn pane_identity(socket: &str, pane: &str, deadline: Instant) -> Result<String, String> {
    pane_identity_with(tmux(socket), pane, deadline)
}

fn pane_identity_with(mut command: Command, pane: &str, deadline: Instant) -> Result<String, String> {
    let output = native_output(command.args(["display-message", "-p", "-t", pane,
        &format!("#{{pane_dead}}|#{{pane_pid}}|#{{pid}}|#{{socket_path}}|#{{{}}}", crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION)]), deadline)?;
    if !output.success { return Err("pane_gone".into()); }
    checked_pane_identity(output.stdout.trim().to_owned())
}

fn checked_pane_identity(identity: String) -> Result<String, String> {
    let fields: Vec<_> = identity.split('|').collect();
    if fields.get(4).is_some_and(|exit| exit.trim().parse::<i32>().is_ok()) {
        return Err("recipient_provider_exited".into());
    }
    if fields.len() < 4 || fields[0] != "0" || fields[1].parse::<u32>().ok().filter(|p| *p > 0).is_none() {
        return Err("pane_gone: no live physical identity".into());
    }
    Ok(identity)
}

const INVALID_MODE: &str = "pane_mode_observation_failed: invalid mode";

fn pane_in_copy_mode(socket: &str, pane: &str, deadline: Instant) -> Result<bool, String> {
    let mode = native_output(tmux(socket).args(["display-message", "-p", "-t", pane, "#{pane_in_mode}"]), deadline)?;
    if !mode.success { return Err("pane_mode_observation_failed: input withheld".into()); }
    match mode.stdout.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(INVALID_MODE.into()),
    }
}

fn send_mode_cancel(
    socket: &str,
    pane: &str,
    deadline: Instant,
) -> Result<crate::tmux_backend::CommandOutput, String> {
    // This is a tmux mode command, never Escape/C-c to the provider.
    native_output(
        tmux(socket).args(["send-keys", "-t", pane, "-X", "cancel"]),
        deadline,
    )
}

fn cancel_copy_mode(socket: &str, pane: &str, deadline: Instant) -> Result<bool, String> {
    if !pane_in_copy_mode(socket, pane, deadline)? {
        return Ok(false);
    }
    let cancelled = send_mode_cancel(socket, pane, deadline)?;
    if !cancelled.success { return Err(format!("copy_mode_cancel_failed: {}", cancelled.stderr.trim())); }
    Ok(true)
}

fn verify_identity(socket: &str, pane: &str, observed: &str, expected_pid: Option<u32>, deadline: Instant) -> Result<(), String> {
    if pane_identity(socket, pane, deadline)? != observed { return Err("identity_mismatch: pane changed".into()); }
    if let Some(mut pid) = expected_pid {
        let pane_pid = observed.split('|').nth(1).and_then(|s| s.parse::<u32>().ok()).ok_or("invalid pane pid")?;
        // A wrapper shell may own the PTY while the registered provider is its
        // descendant. Never accept merely another live PID elsewhere on the host.
        for _ in 0..32 {
            if pid == pane_pid { return Ok(()); }
            let output = native_output(Command::new("ps").args(["-o", "ppid=", "-p", &pid.to_string()]), deadline)?;
            let Some(parent) = output.stdout.trim().parse::<u32>().ok().filter(|p| *p > 0 && *p != pid) else { break; };
            pid = parent;
        }
        return Err("identity_mismatch: registered process no longer owns this pane".into());
    }
    Ok(())
}

fn reject_non_composer(text: &str) -> Result<(), String> {
    legacy_business_surface(text).map(|_| ())
}

fn legacy_business_surface(text: &str) -> Result<InputSurface, String> {
    use crate::provider::{classify_claude_startup_screen, StartupScreenDecision};
    let surface = if classify_claude_startup_screen(text) == StartupScreenDecision::AnswerWorkspaceTrust {
        InputSurface::StartupRiskWarning
    } else {
        team_agent_contract::providers::claude::interaction::surface(text)
    };
    if matches!(surface, InputSurface::StartupRiskWarning | InputSurface::Starting | InputSurface::Fault) {
        // A trust decision is not text input. Never select, cancel, or confirm it
        // on the caller's behalf; the durable sender can return immediately.
        return Err(non_composer(surface));
    }
    Ok(surface)
}

fn pane_width(socket: &str, pane: &str, deadline: Instant) -> Option<usize> {
    raw_display(socket, pane, "#{pane_width}", deadline)
        .ok()?
        .parse()
        .ok()
}

fn claude_input(
    text: &str,
    socket: &str,
    pane: &str,
    deadline: Instant,
    paste: Option<&str>,
) -> Result<(InputSurface, String), String> {
    reject_non_composer(text)?;
    crate::provider::claude_composer_with_paste(text, || pane_width(socket, pane, deadline), paste)
        .ok_or_else(|| non_composer(InputSurface::ShellOrUnknown))
}

fn capture_screen(
    socket: &str,
    pane: &str,
    deadline: Instant,
) -> Result<crate::tmux_backend::CommandOutput, String> {
    // Never use a historical composer in scrollback as proof of readiness.
    let capture = native_output(
        tmux(socket).args(["capture-pane", "-p", "-t", pane, "-S", "0"]),
        deadline,
    );
    match capture {
        Ok(frame) if frame.success => Ok(frame),
        Ok(_) => Err("composer_surface_observation_failed: input withheld".into()),
        Err(error) => Err(format!("composer_surface_observation_failed: {error}")),
    }
}

fn guard_non_composer(
    socket: &str,
    pane: &str,
    claude: bool,
    deadline: Instant,
) -> Result<(), String> {
    let frame = capture_screen(socket, pane, deadline)?;
    if claude {
        claude_input(&frame.stdout, socket, pane, deadline, None).map(|_| ())
    } else {
        reject_non_composer(&frame.stdout)
    }
}

fn wait_for_draft(socket: &str, pane: &str, deadline: Instant) -> Result<(), String> {
    let mut held = false;
    while Instant::now() < deadline {
        // Only a proven draft may delay send. A failed capture cannot clear
        // that draft or turn an expired contention budget into a dialog.
        let capture = capture_screen(socket, pane, deadline);
        if held && Instant::now() >= deadline {
            break;
        }
        match capture {
            Ok(frame) => {
                let (_, draft) = claude_input(&frame.stdout, socket, pane, deadline, None)?;
                if draft.is_empty() {
                    return Ok(());
                }
                held = true;
            }
            Err(error) if !held => return Err(error),
            Err(_) => {}
        }
        std::thread::sleep(
            Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    Err("composer_contention_timeout: draft remained until the input deadline; preserve or clear it before a new send".into())
}

fn input_lock(identity: &str, pane: &str, deadline: Instant) -> Result<std::fs::File, String> {
    input_lock_in(&std::env::temp_dir(), identity, pane, deadline)
}
fn input_lock_in(temp: &Path, identity: &str, pane: &str, deadline: Instant) -> Result<std::fs::File, String> {
    #[cfg(unix)] let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))] let uid = 0;
    let root = temp.join(format!("team-agent-input-{uid}"));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)] { use std::os::unix::fs::DirBuilderExt; builder.mode(0o700); }
    builder.create(&root).map_err(|e| e.to_string())?;
    let key = format!("{:x}.lock", Sha256::digest(format!("{identity}\0{pane}").as_bytes()));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600).custom_flags(libc::O_NOFOLLOW); }
    let file = options.open(root.join(key)).map_err(|e| e.to_string())?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err("input_contention_timeout: 60s; message is safe in inbox".into()),
            Err(error) => return Err(error.to_string()),
        }
    }
}

pub fn send(endpoint: &Endpoint, text: &str) -> Result<Value, String> {
    direct_send_checked(
        (&endpoint.socket, &endpoint.pane_id, &endpoint.dialect),
        text,
        None,
        DirectTarget::Unmanaged,
        Framing::Framed,
        || Ok(()),
        |_| Ok(()),
    )?;
    Ok(
        json!({"status": "sent", "recipient": endpoint.agent, "pane_id": endpoint.pane_id,
        "dialect": endpoint.dialect, "delivery": "physical", "accepted": null}),
    )
}

/// List proven live endpoints and explain unavailable worker addresses.
pub fn locate(workspace: &Path, team: Option<&str>) -> Result<Value, String> {
    let snapshot = snapshot(workspace)?;
    let selectors: Vec<Option<String>> = if let Some(team) = team {
        vec![Some(team.to_string())]
    } else if let Some(teams) = snapshot
        .get("teams")
        .and_then(Value::as_object)
        .filter(|t| !t.is_empty())
    {
        teams.keys().cloned().map(Some).collect()
    } else {
        vec![None]
    };
    let mut endpoints = Vec::new();
    let mut unavailable: Vec<Value> = Vec::new();
    for team in selectors {
        let directory = directory(workspace, team.as_deref())?;
        for agent in std::iter::once("leader".to_string()).chain(directory.agents()) {
            #[cfg(unix)]
            if agent == "leader" && directory.state["leader_receiver"].get("host").is_some() {
                let r = &directory.state["leader_receiver"];
                if crate::leader::start::rpc::process::live(&directory.workspace, r) {
                    let mut item = json!({"workspace":directory.workspace,"team":directory.team,"agent":agent,"provider":r["provider"],"host":r["host"],"transport_kind":r["mode"]});
                    if r["host"] == "process" {
                        item["attach"] = json!(crate::structured::attach_command(
                            &directory.workspace,
                            directory.team.as_deref().unwrap_or_default(),
                            &agent
                        ))
                    }
                    endpoints.push(item);
                } else {
                    unavailable.push(json!({"workspace":directory.workspace,"team":directory.team,"agent":agent,"delivery_error":"structured leader not verified"}))
                }
                continue;
            }
            let live = (|| {
                let endpoint = directory.endpoint(&agent)?;
                #[cfg(unix)]
                if crate::structured::managed(directory.recipient(&agent)?) {
                    crate::pi_rpc::probe(&directory.workspace, directory.team.as_deref().ok_or("pi_rpc: team missing")?, &agent)?;
                    return Ok(endpoint);
                }
                directory.verify_endpoint(&agent, &endpoint, Instant::now() + Duration::from_secs(5))?;
                let output = tmux(&endpoint.socket)
                    .args(["display-message", "-p", "-t", &endpoint.pane_id, "#{pane_dead}"])
                    .output().map_err(|e| e.to_string())?;
                if !output.status.success() {
                    return Err(format!("tmux observation failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
                }
                if output.stdout != b"0\n" { return Err("pane_not_live".into()); }
                Ok(endpoint)
            })();
            match live {
                Ok(endpoint) => {
                    let mut item = json!({"workspace":directory.workspace,"team":directory.team,
                        "agent":endpoint.agent,"socket":endpoint.socket,"pane_id":endpoint.pane_id,"dialect":endpoint.dialect});
                    #[cfg(unix)]
                    {
                        let recipient = directory.recipient(&agent)?;
                        if recipient.get("nested_worker").is_none() {
                            let team = directory.team.as_deref().unwrap_or_default();
                            if crate::pi_rpc::selected(recipient) {
                                item["pi_rpc_attach"] = json!(crate::pi_rpc::attach_command(
                                    &directory.workspace,
                                    team,
                                    &agent
                                ));
                            } else if crate::structured::managed(recipient) {
                                item["attach"] = json!(crate::structured::attach_command(
                                    &directory.workspace,
                                    team,
                                    &agent
                                ));
                            }
                        }
                    }
                    endpoints.push(item);
                }
                Err(error) if agent != "leader" || error.starts_with("leader_identity_") => {
                    let action = directory.recovery_action(&agent, &error);
                    unavailable.push(json!({"workspace":directory.workspace,"team":directory.team,"agent":agent,
                        "candidate":null,"delivery_error":error,"action":action}));
                }
                Err(_) => {}
            }
        }
    }
    Ok(json!({"endpoints": endpoints, "unavailable":unavailable}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn provider_exit_receipt_overrides_live_wrapper_pid() {
        for exit in ["0", "1", "137"] {
            assert_eq!(super::checked_pane_identity(format!("0|123|456|/tmp/test.sock|{exit}")).unwrap_err(), "recipient_provider_exited");
        }
        assert!(super::checked_pane_identity("0|123|456|/tmp/test.sock|running".into()).is_ok());
        assert!(super::checked_pane_identity("0|123|456|/tmp/test.sock|".into()).is_ok());
        assert!(super::checked_pane_identity("1|123|456|/tmp/test.sock|".into()).is_err());
    }

    use super::*;

    #[test]
    #[serial_test::serial(env)]
    fn legacy_leader_delivery_needs_live_non_worker_not_nonce() {
        let root = std::env::temp_dir().join(format!("ta-local-leader-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
        let endpoint = root.join("leader.sock").to_string_lossy().into_owned();
        let pane = crate::transport::PaneInfo {
            pane_id: crate::transport::PaneId::new("%0"), session: crate::transport::SessionName::new("leader"),
            window_index: None, window_name: None, pane_index: None, tty: None,
            current_command: Some("bash".into()), current_path: Some(root.clone()),
            active: false, pane_pid: Some(123), leader_env: Default::default(),
        };
        let mut state = json!({"team_key":"a", "tmux_socket":endpoint, "agents":{},
            "leader_receiver":{"pane_id":"%0","provider":"pi"}});
        let mut outcomes = Vec::new();
        for case in 0..5 {
            match case {
                1 => state["leader_receiver"]["binding_nonce"] = json!("obsolete"),
                2 => state["agents"]["worker"] = json!({"pane_id":"%0","pane_pid":123,"status":"running"}),
                3 => { state["agents"]["worker"].as_object_mut().unwrap().remove("pane_pid"); },
                4 => state["agents"]["worker"]["tmux_socket"] = json!("/tmp/another-leader-server"),
                _ => {}
            }
            std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
            let transport = crate::transport::test_support::OfflineTransport::default()
                .with_tmux_endpoint(&endpoint).with_targets(vec![pane.clone()]);
            let result = crate::transport_factory::with_leader_endpoint_transport(&endpoint, transport, || {
                let directory = directory(&root, Some("a")).unwrap();
                directory.verify_endpoint("leader", &directory.endpoint("leader").unwrap(), Instant::now()+Duration::from_secs(1))
            });
            outcomes.push(result);
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert!(outcomes[0].is_ok() && outcomes[1].is_ok());
        assert!(outcomes[2].as_ref().unwrap_err().contains("worker_collision"));
        assert!(outcomes[3].as_ref().unwrap_err().contains("worker_collision"));
        assert!(outcomes[4].is_ok());
    }

    #[test]
    #[serial_test::serial(env)]
    fn leader_delivery_fences_recorded_pid_and_conflicting_nonce() {
        let root = std::env::temp_dir().join(format!("ta-leader-fence-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
        let endpoint = root.join("leader.sock").to_string_lossy().into_owned();
        let state = json!({"team_key":"a", "tmux_socket":endpoint, "agents":{},
            "leader_receiver":{"pane_id":"%0","provider":"pi","pane_pid":123,"binding_nonce":"bound"}});
        std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        for (pid, nonce, expected_error) in [
            (Some(123), None, None),
            (Some(123), Some(""), None),
            (Some(123), Some("bound"), None),
            (Some(999), None, Some("leader_identity_pid_mismatch")),
            (None, None, Some("leader_identity_pid_mismatch")),
            (Some(123), Some("foreign"), Some("leader_identity_nonce_mismatch")),
        ] {
            let mut pane = crate::transport::PaneInfo {
                pane_id: crate::transport::PaneId::new("%0"), session: crate::transport::SessionName::new("leader"),
                window_index: None, window_name: None, pane_index: None, tty: None,
                current_command: Some("bash".into()), current_path: Some(root.clone()),
                active: false, pane_pid: pid, leader_env: Default::default(),
            };
            if let Some(nonce) = nonce {
                pane.leader_env.insert(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY.into(), nonce.into());
            }
            let transport = crate::transport::test_support::OfflineTransport::default()
                .with_tmux_endpoint(&endpoint).with_targets(vec![pane]);
            crate::transport_factory::with_leader_endpoint_transport(&endpoint, transport, || {
                let directory = directory(&root, Some("a")).unwrap();
                let result = directory.verify_endpoint("leader", &directory.endpoint("leader").unwrap(), Instant::now()+Duration::from_secs(1));
                if let Some(expected) = expected_error {
                    let error = result.unwrap_err();
                    assert!(error.starts_with(expected), "{error}");
                    assert!(directory.recovery_action("leader", &error).unwrap().contains("claim-leader"));
                } else { assert!(result.is_ok(), "{result:?}"); }
            });
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[serial_test::serial(env)]
    fn explicit_team_key_wins_but_default_delivery_refuses_multiple_alive_teams() {
        let _env = crate::hermetic::HermeticTestEnv::enter("team-key");
        let root = std::env::temp_dir().join(format!("ta-team-key-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
        let state = json!({"active_team_key":"regressions-20261101", "teams": {
            "regressions-20261101": {"session_name":"actual-session", "agents":{}},
            "current": {"session_name":"team-regressions-20261101", "team_name":"regressions-20261101", "agents":{"reviewer":{"status":"running"}}}
        }});
        std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        for requested in [Some("regressions-20261101"), Some("actual-session")] {
            let selected = directory_with_reason(&root, requested).unwrap();
            assert_eq!(selected.team.as_deref(), Some("regressions-20261101"));
            assert_eq!(selected.state["session_name"], "actual-session");
        }
        let refused = directory_with_reason(&root, None).err().expect("unscoped multi-team refusal");
        assert_eq!(refused.code, "name_ambiguous");
        assert_eq!(refused.candidates.len(), 2);
        assert!(crate::inbox_store::read(&root, "leader", 10, None).is_err());
        let command = ["send", "leader", "must-not-route", "--mailbox"].map(str::to_string);
        assert_ne!(crate::cli::run(&command, &root), crate::cli::ExitCode::Ok);
        assert!(!root.join(".team/inbox").exists(), "ambiguous send must have no storage effect");
        assert_eq!(directory_for_recipient(&root, None, "reviewer").unwrap().team.as_deref(), Some("current"));
        assert_eq!(directory_for_recipient(&root, Some("regressions-20261101"), "reviewer").unwrap().team.as_deref(), Some("regressions-20261101"));
        let command = ["send", "reviewer", "unique-recipient", "--mailbox"].map(str::to_string);
        assert_eq!(crate::cli::run(&command, &root), crate::cli::ExitCode::Ok);
        assert_eq!(crate::inbox_store::read(&root, "reviewer", 10, Some("current")).unwrap()["messages"][0]["content"], "unique-recipient");
        let command = ["send", "leader", "explicit-team", "--mailbox", "--team", "current"].map(str::to_string);
        assert_eq!(crate::cli::run(&command, &root), crate::cli::ExitCode::Ok);
        assert_eq!(crate::inbox_store::read(&root, "leader", 10, Some("current")).unwrap()["messages"][0]["content"], "explicit-team");
        assert_eq!(directory_with_reason(&root, Some("current")).unwrap().team.as_deref(), Some("current"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn leader_self_exclusion_is_socket_qualified() {
        let target = Endpoint { agent: "leader".into(), socket: "/tmp/leader-a.sock".into(), pane_id: "%0".into(), dialect: "pi".into() };
        assert!(leader_target_is_sender(&target, Some("/tmp/leader-a.sock"), Some("%0")));
        assert!(!leader_target_is_sender(&target, Some("/tmp/leader-b.sock"), Some("%0")));
        assert!(!leader_target_is_sender(&target, Some("/tmp/leader-a.sock"), Some("%1")));
        assert!(!leader_target_is_sender(&target, None, Some("%0")));
    }

    #[test]
    fn authoritative_leader_receiver_and_endpoint_take_precedence() {
        let directory = Directory { workspace: PathBuf::from("/controlled-workspace"), team: Some("a".into()), state: json!({
            "leader": {"pane_id": "%1", "tmux_socket": "stale"},
            "leader_receiver": {"pane_id": "%2", "tmux_endpoint": "/tmp/owned-socket", "tmux_socket": "older"}
        }) };
        let endpoint = directory.endpoint("leader").unwrap();
        assert_eq!(endpoint.pane_id, "%2");
        assert_eq!(endpoint.socket, "/tmp/owned-socket");
    }

    #[test]
    fn missing_socket_uses_the_existing_workspace_namespace_not_the_default_server() {
        let mut directory = Directory { workspace: PathBuf::from("/controlled-workspace"), team: Some("a".into()), state: json!({
            "agents": {"worker": {"pane_id": "%3", "status": "running"}}
        }) };
        assert_eq!(directory.endpoint("worker").unwrap().socket, crate::tmux_backend::socket_name_for_workspace(&directory.workspace));
        directory.state["tmux_socket"] = json!("default");
        assert_eq!(directory.endpoint("worker").unwrap().socket, "default");
    }
}
