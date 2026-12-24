//! Adapter from the contract's published tmux receipt to the common relay.
//! The pane belongs to the supervisor; only the child is the native process.
use super::{
    backend::{self, Backend},
    pump,
};
use crate::structured::{
    self,
    identity::{self, Proof, Scope, Target},
    Marker, Probe, INVALID,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use team_agent_contract::{
    contract::types::SeatId, host::process::process_parent_birth, providers::owned_relay_worker,
};

fn wait(path: &Path) -> Result<Vec<u8>, String> {
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        match fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => break,
            _ => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    Err(INVALID.into())
}

pub(crate) struct Worker {
    dir: PathBuf,
    grant: Value,
    session: Option<team_agent_contract::providers::Session>,
}

impl Worker {
    pub(crate) fn dialect(
        &self,
    ) -> Result<Option<Box<dyn team_agent_contract::structured::Dialect>>, String> {
        match &self.session {
            Some(session) => (self.leaf_launch()?.dialect)(session).map(Some),
            None => Ok(None),
        }
    }

    pub(crate) fn leaf_launch(&self) -> Result<&'static team_agent_contract::providers::Launch, String> {
        team_agent_contract::providers::structured_leaf(
            self.grant["observation"]["provider"]
                .as_str()
                .ok_or(INVALID)?,
        )
        .and_then(|leaf| leaf.launch.require("launch").ok())
        .ok_or_else(|| INVALID.into())
    }

    pub(crate) fn model(&self, actual: Option<String>) -> Result<Option<String>, String> {
        if let Some(session) = &self.session {
            if !(self.leaf_launch()?.accept_model)(&session.model, actual.as_deref()) {
                return Err(INVALID.into());
            }
            return Ok(Some(session.model.clone()));
        }
        Ok(actual)
    }
    pub(crate) fn release(
        &self,
        proof: &Proof,
        marker: &Marker,
        mut params: Value,
    ) -> Result<Value, String> {
        identity::create(
            &self.dir.join("relay-native"),
            &json!({"pid":proof.pi,"marker":marker}),
        )?;
        let binding = wait(&self.dir.join("relay-open"))?;
        if Some(binding.as_slice())
            != self.grant["observation"]["binding"]
                .as_str()
                .map(str::as_bytes)
            || (self.session.is_none() && params["model"] != self.grant["model"])
        {
            return Err(INVALID.into());
        }
        if self.session.is_some() {
            proof.verify(marker)?;
            return Ok(Value::Null);
        }
        if self.grant["resume"].is_string() {
            params["threadId"] = self.grant["resume"].clone()
        }
        if self.grant["bypass"] == true {
            params["approvalPolicy"] = json!("never");
            params["sandbox"] = json!("danger-full-access");
        } else {
            params["sandbox"] = json!("workspace-write")
        }
        proof.verify(marker)?;
        Ok(params)
    }
    pub(crate) fn session(&self, state: &Probe) -> Result<(), String> {
        if self.grant["resume"]
            .as_str()
            .is_some_and(|id| id != state.session_id)
            || self.grant["model"] != json!(state.model)
        {
            return Err(INVALID.into());
        }
        identity::create(
            &self.dir.join("relay-session"),
            &json!({"thread":state.session_id,"cwd":state.cwd,"pid":state.pi_pid,"model":state.model,
            "binding":self.grant["observation"]["binding"]}),
        )?;
        Ok(())
    }
}

pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    let [dir, command, tail @ ..] = args else {
        return Err(INVALID.into());
    };
    let dir = PathBuf::from(dir);
    let grant: Value =
        serde_json::from_slice(&wait(&dir.join("relay-grant"))?).map_err(|_| INVALID)?;
    let observation = &grant["observation"];
    let owner = &observation["directory"]["owner"];
    let pid = std::process::id();
    let birth = process_parent_birth(pid).map_err(|_| INVALID)?.1;
    let cwd = std::env::current_dir().map_err(|_| INVALID)?;
    if !observation["provider"]
        .as_str()
        .is_some_and(owned_relay_worker)
        || observation["pane_pid"] != pid
        || observation["birth_identity"] != birth
        || observation["directory"]["path"] != json!(dir)
        || observation["cwd"]["path"] != json!(cwd)
        || !std::env::var("TMUX_PANE").is_ok_and(|p| observation["pane"] == p)
    {
        return Err(INVALID.into());
    }
    let id = observation["provider"].as_str().ok_or(INVALID)?;
    let (session, tools) = if let Some(leaf) = team_agent_contract::providers::structured_leaf(id) {
        let launch = leaf.launch.require("launch").map_err(|_| INVALID)?;
        let session: team_agent_contract::providers::Session =
            serde_json::from_value(grant["session"].clone()).map_err(|_| INVALID)?;
        if command != leaf.descriptor.identity.binary
            || session.cwd != cwd
            || json!(session.resume) != grant["resume"]
            || session.model != grant["model"]
            || session.bypass != grant["bypass"]
            || (launch.invocation)(&session)
                .map_err(|_| INVALID)?
                .arguments
                != tail
        {
            return Err(INVALID.into());
        }
        let tools = session.tools.arguments.clone();
        (Some(session), tools)
    } else {
        if command != "codex" || tail.first().is_none_or(|m| m != "app-server") {
            return Err(INVALID.into());
        }
        let key = tail
            .iter()
            .find_map(|v| v.strip_prefix("mcp_servers.team_orchestrator.args="))
            .ok_or(INVALID)?;
        (
            None,
            serde_json::from_str::<Vec<String>>(key).map_err(|_| INVALID)?,
        )
    };
    let read = |name: &str| {
        tools
            .windows(2)
            .find(|p| p[0] == name)
            .map(|p| p[1].clone())
            .ok_or(INVALID)
    };
    let team = read("--team")?;
    let agent = read("--seat")?;
    if owner["seat"] != agent
        || owner["instance"] != read("--instance")?
        || (session.is_some() && owner["generation"].as_u64() != read("--generation")?.parse().ok())
        || read("--workspace")? != cwd.to_string_lossy()
    {
        return Err(INVALID.into());
    }
    let prepared = structured::prepare(&cwd, &team, &agent)?;
    let target = Target::contract(
        Scope {
            workspace: cwd,
            team,
            agent,
            marker: prepared.marker.clone(),
        },
        observation,
    )?;
    structured::relay::serve_native(
        target,
        command,
        &args[2..],
        Some(&Worker {
            dir,
            grant,
            session,
        }),
    )
}

/// The pane and the native image have different PIDs; never project one as the other.
pub(crate) fn carrier(
    seat: &team_agent_contract::orchestration::store::SeatRecord,
) -> Option<(u32, String, Value)> {
    let target = seat.physical_target().ok()?;
    let read = |name: &str| -> Option<Value> {
        serde_json::from_slice(&fs::read(target.directory.path.join(name)).ok()?).ok()
    };
    let grant = read("relay-grant")?;
    let native = read("relay-native")?;
    let obs = &grant["observation"];
    if obs["directory"]["owner"] != json!(seat.identity)
        || obs["binding"] != target.binding
        || obs["pane_pid"] != target.process.parent
        || native["pid"] != target.process.identity.pid
    {
        return None;
    }
    Some((
        target.process.parent,
        obs["birth_identity"].as_str()?.into(),
        native["marker"].clone(),
    ))
}

pub(crate) fn target(
    d: &crate::direct_delivery::Directory,
    agent: &str,
    tools: bool,
) -> Result<Target, String> {
    let team = d.team.as_deref().ok_or(INVALID)?;
    if d.native_seat(agent)?.is_none() {
        return Err(INVALID.into());
    }
    let mut backend = Backend::open_readonly(&d.workspace, team).map_err(|_| INVALID)?;
    let id = SeatId::new(agent).map_err(|_| INVALID)?;
    let seat = backend
        .store
        .seat(&id)
        .map_err(|_| INVALID)?
        .ok_or(INVALID)?;
    let physical = seat.physical_target().map_err(|_| INVALID)?;
    let row = &d.state["agents"][agent];
    let session = seat.session.as_ref().ok_or(INVALID)?;
    if !owned_relay_worker(seat.provider.as_str())
        || row["contract_instance"] != seat.identity.instance.as_str()
        || row["contract_scope"] != seat.identity.scope.as_str()
        || row["generation"] != seat.identity.generation.0
        || session.source != seat.identity
        || session.provider != seat.provider
        || session.native != seat.native
        || session.cwd != seat.cwd
        || row["session_id"] != session.native_session.as_str()
        || row["native_pane"] != seat.pane
        || row["native_endpoint"] != seat.endpoint
    {
        return Err(INVALID.into());
    }
    backend::validate_delivery_target(&backend.binding, &seat, Duration::from_secs(3))
        .map_err(|_| INVALID)?;
    let read = |key: &str| -> Result<Value, String> {
        let bytes = fs::read(physical.directory.path.join(key)).map_err(|_| INVALID)?;
        serde_json::from_slice(&bytes).map_err(|_| INVALID.into())
    };
    let grant = read("relay-grant")?;
    let native = read("relay-native")?;
    let observed = read("relay-session")?;
    if row[seat.provider.as_str()] != native["marker"]
        || row["provider"] != seat.provider.as_str()
        || grant["observation"]["provider"] != seat.provider.as_str()
        || row["status"] != "running"
        || row["explicit_stop"] == true
        || row["pane_pid"] != physical.process.parent
        || row["pane_birth_identity"] != grant["observation"]["birth_identity"]
        || row["model"]
            != backend::read_role(&backend.binding, &seat.identity)
                .map_err(|_| INVALID)?
                .model
    {
        return Err(INVALID.into());
    }
    let marker: Marker = serde_json::from_value(native["marker"].clone()).map_err(|_| INVALID)?;
    let proof = Proof::read(&marker)?;
    if proof.pi != physical.process.identity.pid
        || proof.relay != physical.process.parent
        || grant["observation"]["binding"] != seat.binding_key
        || grant["observation"]["directory"]["owner"] != json!(seat.identity)
        || observed["pid"] != proof.pi
        || observed["model"] != row["model"]
        || observed["thread"] != row["session_id"]
        || observed["cwd"] != json!(seat.cwd.path)
    {
        return Err(INVALID.into());
    }
    if tools
        && !pump::status_worker_readiness(&mut backend, agent, row).is_ok_and(|(ready, _)| ready)
    {
        return Err(format!("{}: team tools not loaded", seat.provider.as_str()));
    }
    Target::contract(
        Scope {
            workspace: d.workspace.clone(),
            team: team.into(),
            agent: agent.into(),
            marker,
        },
        &grant["observation"],
    )
}
