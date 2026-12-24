use super::{
    identity::{nonce, peer, Proof, Target},
    lifecycle::{Action, Intent},
    protocol::{self, Probe, Request},
    Marker, Result, FAILED, INVALID, TIMEOUT,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Pinned to the current process tree, socket inode and seat lifetime. Reuse
/// this handle to retire a frozen old generation after publishing a replacement.
#[derive(Clone)]
pub struct Client {
    target: Target,
    proof: Proof,
}
pub fn connect(workspace: &Path, team: &str, agent: &str) -> Result<Client> {
    let directory =
        crate::direct_delivery::directory(workspace, Some(team)).map_err(|_| INVALID)?;
    Client::resolve(&directory, agent)
}

pub fn probe(workspace: &Path, team: &str, agent: &str) -> Result<Probe> {
    let d = crate::direct_delivery::directory(workspace, Some(team)).map_err(|_| INVALID)?;
    Client::delivery(&d, agent)
        .and_then(|client| client.probe())
        .map_err(|error| super::route_error(super::route(super::row(&d.state, agent)), error))
}

pub fn attach(workspace: &Path, team: &str, agent: &str) -> Result<()> {
    attach_stream(workspace, team, agent, false, true)
}
pub(super) fn attach_stream(
    workspace: &Path,
    team: &str,
    agent: &str,
    envelope: bool,
    pi_only: bool,
) -> Result<()> {
    let directory =
        crate::direct_delivery::directory(workspace, Some(team)).map_err(|_| INVALID)?;
    let route = super::route(super::row(&directory.state, agent));
    (|| {
        let target = Target::for_attach(&directory, agent)?;
        let proof = Proof::read(&target.scope.marker)?;
        let client = Client { target, proof };
        if pi_only {
            if client.target.protocol != super::host::Protocol::Typed {
                return Err("pi-rpc attach requires Pi".into());
            }
            client.attach()
        } else {
            client.stream(envelope)
        }
    })()
    .map_err(|error| super::route_error(route, error))
}

impl Client {
    pub(crate) fn resolve(
        directory: &crate::direct_delivery::Directory,
        agent: &str,
    ) -> Result<Self> {
        Self::from_target(Target::resolve(directory, agent)?)
    }
    pub(crate) fn delivery(
        directory: &crate::direct_delivery::Directory,
        agent: &str,
    ) -> Result<Self> {
        Self::from_target(Target::delivery(directory, agent)?)
    }
    fn from_target(target: Target) -> Result<Self> {
        let proof = Proof::read(&target.scope.marker)?;
        Ok(Self { target, proof })
    }
    pub fn marker(&self) -> &Marker {
        &self.target.scope.marker
    }

    fn verify(&self, retiring: bool) -> Result<()> {
        if self.proof != Proof::read(self.marker())? {
            return Err(INVALID.into());
        }
        if retiring {
            self.target.carrier(self.proof.relay)?;
        } else {
            self.target
                .verify(self.proof.relay, Instant::now() + TIMEOUT)?;
        }
        Ok(())
    }
    fn request(
        &self,
        op: &str,
        rid: &str,
        inject: Option<(&str, &str, Option<&str>)>,
        action: Option<Action>,
    ) -> Result<(Value, BufReader<UnixStream>)> {
        let verify = || {
            if matches!(op, "attach" | "attach-kind") {
                self.target
                    .verify_attach(&self.proof, Instant::now() + TIMEOUT)
            } else {
                self.verify(action == Some(Action::Retire))
            }
        };
        verify()?;
        let mut stream = UnixStream::connect(&self.marker().socket).map_err(|_| FAILED)?;
        if peer(&stream)? != self.proof.relay {
            return Err(INVALID.into());
        }
        verify()?;
        let timeout = if action.is_some() {
            Duration::from_secs(20)
        } else {
            TIMEOUT + Duration::from_secs(2)
        };
        stream.set_read_timeout(Some(timeout)).map_err(|_| FAILED)?;
        stream
            .set_write_timeout(Some(TIMEOUT))
            .map_err(|_| FAILED)?;
        let request = Request {
            v: 1,
            rid: rid.into(),
            op: op.into(),
            target: self.target.clone(),
            message_id: inject.map(|v| v.0.into()),
            record_ref: inject.map(|v| v.1.into()),
            leader_team: inject.and_then(|v| v.2.map(str::to_owned)),
        };
        let _intent = action
            .map(|a| Intent::publish(&self.target, rid, a))
            .transpose()?;
        protocol::send(&mut stream, &request)?;
        let mut reader = BufReader::new(stream);
        let reply = protocol::read(&mut reader, protocol::CONTROL)?;
        if reply["v"] != 1 || reply["generation"] != self.marker().generation || reply["rid"] != rid
        {
            return Err(INVALID.into());
        }
        if reply["ok"] != true {
            return Err(match reply["error"].as_str() {
                Some("occupied") => "occupied",
                Some("busy") if op == "inject" && self.target.protocol.single() => "busy",
                Some("busy") => "pi_rpc: session has pending activity",
                Some("rejected") => "pi_rpc: prompt rejected",
                Some("uncertain") => "uncertain: pi_rpc confirmation unavailable; do not replay",
                _ => FAILED,
            }
            .into());
        }
        if action.is_none() || matches!(action, Some(Action::Thaw | Action::Freeze)) {
            verify()?;
        }
        Ok((reply["data"].clone(), reader))
    }
    pub(crate) fn leader_pid(&self) -> Result<u32> {
        // During nested start/claim the native worker may be synchronously
        // waiting for this command. Verify its lifetime without calling back
        // into its event loop. Independent probes (including doctor) use RPC.
        if self.target.scope.agent != "leader"
            && crate::state::caller::ancestors().contains(&self.proof.pi)
        {
            self.verify(false)?;
            return Ok(self.proof.pi);
        }
        Ok(self.probe()?.pi_pid)
    }

    pub fn probe(&self) -> Result<Probe> {
        let data = self.request("probe", &nonce()?, None, None)?.0;
        let probe: Probe = serde_json::from_value(data).map_err(|_| INVALID)?;
        if probe.pi_pid != self.proof.pi || probe.relay_pid != self.proof.relay {
            return Err(INVALID.into());
        }
        Ok(probe)
    }
    pub fn ready(&self) -> Result<Probe> {
        let state = self.probe()?;
        self.target
            .ready_for_input(state.pi_pid, &self.target.current()?)?;
        self.verify(false)?;
        Ok(state)
    }
    pub fn freeze(&self) -> Result<Probe> {
        let data = self
            .request("drain", &nonce()?, None, Some(Action::Freeze))?
            .0;
        serde_json::from_value(data).map_err(|_| INVALID.into())
    }
    pub fn thaw(&self) -> Result<()> {
        self.request("drain", &nonce()?, None, Some(Action::Thaw))
            .map(|_| ())
    }
    pub fn drain(&self, discard: bool) -> Result<i32> {
        self.finish(if discard {
            Action::Discard
        } else {
            Action::Stop
        })
    }
    pub fn retire(&self) -> Result<i32> {
        self.finish(Action::Retire)
    }
    fn finish(&self, action: Action) -> Result<i32> {
        let data = self.request("drain", &nonce()?, None, Some(action))?.0;
        serde_json::from_value(data["exit_code"].clone()).map_err(|_| INVALID.into())
    }
    pub fn attach(&self) -> Result<()> {
        self.stream(false)
    }
    pub(crate) fn stream(&self, envelope: bool) -> Result<()> {
        let state = if envelope && self.target.current().is_ok() {
            Some(self.probe()?)
        } else {
            None
        };
        let native_kind = envelope && self.target.protocol.single();
        let op = if native_kind { "attach-kind" } else { "attach" };
        let (_, mut reader) = self.request(op, &nonce()?, None, None)?;
        reader
            .get_ref()
            .set_read_timeout(None)
            .map_err(|_| FAILED)?;
        let mut writer = reader.get_ref().try_clone().map_err(|_| FAILED)?;
        std::thread::spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut writer);
            let _ = writer.shutdown(Shutdown::Write);
        });
        let mut stdout = io::stdout().lock();
        // BufReader owns any native bytes coalesced with the handshake.
        let mut seq = 0;
        if let Some(state) = state {
            seq += 1;
            protocol::send(
                &mut stdout,
                &super::envelope(
                    self.target.protocol.provider(),
                    &self.marker().generation,
                    seq,
                    &json!({"sessionId":state.session_id,"cwd":state.cwd,"model":state.model,"busy":!state.idle()}),
                ),
            )?;
        }
        let result = (|| {
            while !reader.fill_buf().map_err(|_| FAILED)?.is_empty() {
                let value = protocol::read(&mut reader, protocol::MAX)?;
                let output = if native_kind {
                    seq += 1;
                    json!({"v":1,"provider":self.target.protocol.provider(),"generation":self.marker().generation,
                        "seq":seq,"kind":value["kind"],"payload":value["payload"]})
                } else if envelope {
                    seq += 1;
                    super::envelope(
                        self.target.protocol.provider(),
                        &self.marker().generation,
                        seq,
                        &value,
                    )
                } else {
                    value
                };
                protocol::send(&mut stdout, &output)?;
            }
            Ok(())
        })();
        let _ = reader.get_ref().shutdown(Shutdown::Both);
        result
    }
}

pub(crate) fn provenance(
    directory: &crate::direct_delivery::Directory,
    agent: &str,
) -> Option<Value> {
    if agent == "leader" && directory.state["leader_receiver"]["host"] == "external" {
        return crate::leader::start::rpc::external::provenance(directory);
    }
    Target::delivery(directory, agent)
        .ok()
        .map(|t| t.provenance(directory))
}
pub(crate) fn inject(
    directory: &crate::direct_delivery::Directory,
    agent: &str,
    rid: &str,
    id: &str,
    reference: &str,
) -> Result<Value> {
    if agent == "leader" && directory.state["leader_receiver"]["host"] == "external" {
        return crate::leader::start::rpc::external::inject(directory, rid, id, reference);
    }
    let client = Client::delivery(directory, agent)?;
    if agent == "leader"
        && directory.state["leader_receiver"]["host"] != "process"
        && crate::direct_delivery::leader_target_is_sender(
            &directory.endpoint(agent)?,
            crate::tmux_backend::socket_name_from_tmux_env().as_deref(),
            std::env::var("TMUX_PANE").ok().as_deref(),
        )
    {
        return Err("leader_identity_self_collision: target is the sender's own pane".into());
    }
    let child = directory
        .team
        .as_deref()
        .filter(|team| *team != client.target.scope.team);
    client
        .request("inject", rid, Some((id, reference, child)), None)
        .map(|v| v.0)
}

pub(super) fn reply(request: &Request, result: Result<Value>) -> Value {
    let mut reply = json!({"v":1,"rid":request.rid,"generation":request.target.scope.marker.generation,"ok":result.is_ok()});
    match result {
        Ok(value) => reply["data"] = value,
        Err(error) => {
            reply["error"] = json!(match error.as_str() {
                "occupied" | "busy" | "rejected" | "uncertain" => error.as_str(),
                _ => "unavailable",
            })
        }
    }
    reply
}
