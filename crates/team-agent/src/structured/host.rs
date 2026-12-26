//! Hosting policy. Only a pane host resolves a tmux endpoint. A process
//! leader still needs a live lease, a matching proof and a native child.
use super::{
    identity::{Marker, Proof, Scope},
    row, Result, INVALID,
};
use crate::{
    direct_delivery::{directory, Directory},
    lifecycle::carrier,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Instant;
use team_agent_contract::providers::owned_relay_worker;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub scope: Scope,
    binding: Value,
    // Preserve v1 control frames for the two existing hosts.
    #[serde(rename = "codex", with = "wire")]
    pub protocol: Protocol,
    pane: String,
    tmux: String,
    pid: u32,
    birth: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Protocol {
    #[default]
    Typed,
    Methods,
    Single(String),
}

/// Native queues allow concurrent, independently correlated submissions. Each
/// submission gets a fresh dialect over the same pinned conversation.
pub(crate) trait NativeQueue: team_agent_contract::structured::Dialect + Sync {
    fn ticket(&self) -> Box<dyn NativeQueue>;
    fn refresh_before_submit(&self) -> bool {
        false
    }
    fn worker_front(&self, _value: &Value) -> bool {
        true
    }
    fn initial(&self, _pipe: &super::queue::Pipe, _pid: u32) -> Result<super::Probe> {
        Err(INVALID.into())
    }
    fn probe(
        &self,
        pipe: &super::queue::Pipe,
        pid: u32,
        agent: &str,
        verify: &dyn Fn() -> Result<Directory>,
    ) -> Result<super::Probe>;
    fn disposition(&self, reply: &Value) -> Result<String>;
    fn discard(&self, _pipe: &super::queue::Pipe) {}
}

impl Protocol {
    pub fn provider(&self) -> &str {
        match self {
            Self::Typed => "pi",
            Self::Methods => "codex",
            Self::Single(id) => id,
        }
    }

    pub fn single(&self) -> bool {
        matches!(self, Self::Single(_))
    }

    pub fn options(&self, args: &[String]) -> Result<Value> {
        match self {
            Self::Methods => crate::codex_app_server::thread_options(args),
            _ => Ok(Value::Null),
        }
    }

    pub fn start(
        &self,
        pipe: &super::queue::Pipe,
        params: Value,
    ) -> Result<Option<Box<dyn NativeQueue>>> {
        match self {
            Self::Typed => Ok(Some(Box::new(crate::pi_rpc::Prompt::default()))),
            Self::Methods => Ok(Some(Box::new(crate::codex_app_server::Conversation::open(
                pipe, params,
            )?))),
            Self::Single(_) => Ok(None),
        }
    }

    pub fn check_front(&self, value: &Value, session: Option<&str>) -> Result<()> {
        match self {
            Self::Methods => crate::codex_app_server::check_front(value, session.ok_or(INVALID)?),
            Self::Typed => Ok(()),
            Self::Single(_) => Err(INVALID.into()),
        }
    }
}

mod wire {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        protocol: &Protocol,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match protocol {
            Protocol::Typed => s.serialize_bool(false),
            Protocol::Methods => s.serialize_bool(true),
            Protocol::Single(id) => s.serialize_str(id),
        }
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Protocol, D::Error> {
        match Value::deserialize(d)? {
            Value::Bool(false) => Ok(Protocol::Typed),
            Value::Bool(true) => Ok(Protocol::Methods),
            Value::String(id) if team_agent_contract::providers::structured_leaf(&id).is_some() => {
                Ok(Protocol::Single(id))
            }
            _ => Err(serde::de::Error::custom("unknown relay protocol")),
        }
    }
}

fn field<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    row[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| INVALID.into())
}

impl Target {
    pub(crate) fn contract(scope: Scope, observation: &Value) -> Result<Self> {
        let pid = observation["pane_pid"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(INVALID)?;
        Ok(Self {
            scope,
            protocol: match field(observation, "provider")? {
                id if team_agent_contract::providers::structured_leaf(id).is_some() => {
                    Protocol::Single(id.into())
                }
                team_agent_contract::providers::codex::APP_SERVER => Protocol::Methods,
                _ => return Err(INVALID.into()),
            },
            pane: field(observation, "pane")?.into(),
            tmux: field(observation, "endpoint")?.into(),
            pid,
            birth: carrier::birth_identity(pid).ok_or(INVALID)?,
            binding: json!({"instance":observation["directory"]["owner"],"grant":observation["binding"]}),
        })
    }

    pub(super) fn matches_pane(&self, r: &Value) -> bool {
        r["pane_id"] == self.pane
            && r["tmux_socket"]
                .as_str()
                .is_some_and(|socket| crate::topology::same_endpoint(socket, &self.tmux))
            && carrier::pane_pid(r) == Some(self.pid)
            && r["pane_birth_identity"] == self.birth
    }

    // A child lease may deliver and probe, never attach or drain the parent.
    pub(super) fn delivery(d: &Directory, agent: &str) -> Result<Self> {
        if agent == "leader"
            && (d.state["leader_receiver"].get("nested_worker").is_some()
                || d.state["team_owner"].get("nested_worker").is_some())
        {
            return super::nested::resolve(d);
        }
        Self::resolve(d, agent)
    }

    pub fn resolve(d: &Directory, agent: &str) -> Result<Self> {
        let r = row(&d.state, agent);
        if agent != "leader"
            && (r["provider"].as_str().is_some_and(owned_relay_worker)
                || r["contract_provider"]
                    .as_str()
                    .is_some_and(owned_relay_worker))
        {
            return crate::contract_runtime::app_server::target(d, agent, false);
        }
        if agent == "leader" && r["status"] != "attached" {
            return Err(INVALID.into());
        }
        if agent == "leader"
            && (r.get("host").is_some() || r["provider"] == "codex")
            && !crate::leader::start::rpc::valid(&d.state, d.team.as_deref().ok_or(INVALID)?, r)
        {
            return Err(INVALID.into());
        }
        if r["host"] == "process" && agent == "leader" {
            return Self::from_record(d, agent, r, String::new(), String::new());
        }
        let endpoint = d.endpoint(agent)?;
        Self::from_record(d, agent, r, endpoint.pane_id, endpoint.socket)
    }

    // A stopped team has no delivery receiver. Only the frontend can remain
    // attached to the original launch, never to a stale or malformed receiver.
    fn retained(d: &Directory, agent: &str) -> bool {
        agent == "leader" && d.state["status"] == "shutdown" && d.state["leader_receiver"].is_null()
    }

    pub fn for_attach(d: &Directory, agent: &str) -> Result<Self> {
        if !Self::retained(d, agent) {
            return Self::resolve(d, agent);
        }
        let owner = &d.state["team_owner"];
        if owner["host"] == "process" && !d.state["leader_client"].is_object() {
            return Self::from_record(d, agent, owner, String::new(), String::new());
        }
        let pane = field(owner, "pane_id")?;
        let socket = field(owner, "tmux_socket")?;
        let launch = &d.state["leader_client"];
        if !launch.is_null()
            && (launch["leader_session_uuid"] != owner["leader_session_uuid"]
                || launch["pane_id"] != pane
                || carrier::pane_pid(launch) != carrier::pane_pid(owner)
                || launch["pane_birth_identity"] != owner["pane_birth_identity"]
                || !crate::topology::same_endpoint(field(launch, "tmux_socket")?, socket))
        {
            return Err(INVALID.into());
        }
        Self::from_record(d, agent, owner, pane.into(), socket.into())
    }

    fn from_record(
        d: &Directory,
        agent: &str,
        r: &Value,
        pane: String,
        tmux: String,
    ) -> Result<Self> {
        if r.get("nested_worker").is_some() {
            return Err(INVALID.into());
        }
        let codex = r["provider"] == "codex";
        let process = r["host"] == "process";
        if process && (r.get("pane_id").is_some() || r.get("tmux_socket").is_some())
            || (!codex && r["provider"] != "pi")
        {
            return Err(INVALID.into());
        }
        let marker: Marker =
            serde_json::from_value(super::marker(r).clone()).map_err(|_| INVALID)?;
        marker.dir()?;
        let binding = if agent == "leader" {
            let uuid = field(r, "leader_session_uuid")?;
            let epoch = r["owner_epoch"]
                .as_u64()
                .filter(|e| *e > 0)
                .ok_or(INVALID)?;
            let owner = &d.state["team_owner"];
            if (!owner["leader_session_uuid"].is_null() && owner["leader_session_uuid"] != uuid)
                || (!owner["owner_epoch"].is_null() && owner["owner_epoch"] != epoch)
                || (!d.state["owner_epoch"].is_null() && d.state["owner_epoch"] != epoch)
            {
                return Err(INVALID.into());
            }
            if (process || codex) && !crate::leader::start::rpc::same_anchor(owner, r) {
                return Err(INVALID.into());
            }
            json!({"leader_session_uuid":uuid,"owner_epoch":epoch,"nonce":r["nonce"]})
        } else {
            if r["provider"] != "pi" || !crate::pi_args::validate(&crate::pi_args::from_row(r)?)?
                || !r["pi_editor_generation"].is_null()
            {
                return Err(INVALID.into());
            }
            json!({"station_instance_id":field(r,"station_instance_id")?})
        };
        let scope = Scope {
            workspace: d.workspace.clone(),
            team: d.team.clone().ok_or(INVALID)?,
            agent: agent.into(),
            marker,
        };
        Ok(Self {
            scope,
            binding,
            protocol: if codex {
                Protocol::Methods
            } else {
                Protocol::Typed
            },
            pane,
            tmux,
            pid: if process {
                r["host_pid"]
                    .as_u64()
                    .and_then(|n| n.try_into().ok())
                    .filter(|n: &u32| *n > 1)
            } else {
                carrier::pane_pid(r)
            }
            .ok_or(INVALID)?,
            birth: field(
                r,
                if process {
                    "host_birth"
                } else {
                    "pane_birth_identity"
                },
            )?
            .into(),
        })
    }

    pub fn verify_attach(&self, proof: &Proof, deadline: Instant) -> Result<()> {
        let s = &self.scope;
        if Proof::read(&s.marker)? != *proof {
            return Err(INVALID.into());
        }
        let d = directory(&s.workspace, Some(&s.team)).map_err(|_| INVALID)?;
        // Includes the original marker, logical session, epoch, pane and carrier.
        if Self::for_attach(&d, &s.agent)? != *self {
            return Err(INVALID.into());
        }
        if self.pane.is_empty() || self.protocol != Protocol::Typed && s.agent != "leader" {
            return self.carrier(proof.relay);
        }
        if Self::retained(&d, &s.agent) {
            d.verify_retained_pi_frontend(&self.tmux, &self.pane, self.pid, deadline)
                .map_err(|_| INVALID)?;
        } else {
            d.verify_pi_rpc(&s.agent, self.pid, deadline)
                .map_err(|_| INVALID)?;
        }
        self.carrier(proof.relay)
    }

    pub fn current(&self) -> Result<Directory> {
        let s = &self.scope;
        let d = directory(&s.workspace, Some(&s.team)).map_err(|_| INVALID)?;
        if Self::resolve(&d, &s.agent)? != *self {
            return Err(INVALID.into());
        }
        Ok(d)
    }
    pub fn verify(&self, relay: u32, deadline: Instant) -> Result<Directory> {
        let d = self.current()?;
        if !(self.pane.is_empty()
            || self.protocol != Protocol::Typed && self.scope.agent != "leader")
        {
            d.verify_pi_rpc(&self.scope.agent, self.pid, deadline)
                .map_err(|_| INVALID)?;
        }
        self.carrier(relay)?;
        Ok(d)
    }
    pub fn carrier(&self, relay: u32) -> Result<()> {
        if carrier::birth_identity(self.pid).as_deref() != Some(&self.birth)
            || self.pane.is_empty() && relay != self.pid
            || !descendant(relay, self.pid)
        {
            return Err(INVALID.into());
        }
        Ok(())
    }
    pub(super) fn ready_for_input(
        &self,
        pid: u32,
        d: &crate::direct_delivery::Directory,
    ) -> Result<()> {
        let s = &self.scope;
        if self.protocol != Protocol::Typed && s.agent != "leader" {
            if crate::contract_runtime::app_server::target(d, &s.agent, true)? != *self {
                return Err(INVALID.into());
            }
        } else if !crate::mcp_server::readiness::scoped_carrier(
            &s.workspace,
            &s.team,
            &s.agent,
            pid,
        ) {
            return Err("scoped tools handshake missing".into());
        }
        if s.agent == "leader"
            && !crate::leader::start::rpc::process::registered(
                &s.workspace,
                &d.state["leader_receiver"],
            )
        {
            return Err(INVALID.into());
        }
        Ok(())
    }

    pub fn provenance(&self, inbox: &Directory) -> Value {
        let mut value =
            json!({"v":1,"generation":self.scope.marker.generation,"binding":self.binding});
        if inbox.team.as_deref() != Some(&self.scope.team) {
            let r = &inbox.state["leader_receiver"];
            value["leader"] = json!({"leader_session_uuid":r["leader_session_uuid"],
                "owner_epoch":r["owner_epoch"],"nonce":r["nonce"]});
        }
        value
    }
}

fn descendant(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..64 {
        if pid == ancestor {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        pid = crate::platform::argv::parent_pid(pid).unwrap_or(0);
    }
    false
}
