use super::{
    client::reply,
    host::NativeQueue,
    identity::{self, Marker, Prepared, Proof, Target},
    lifecycle::{Action, Intent},
    protocol::{self, Probe, Request},
    queue::Pipe,
    single::Single,
    Result, FAILED, INVALID, TIMEOUT,
};
use serde_json::{json, Value};
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::SyncSender,
    Arc, Mutex,
};
use std::time::Instant;

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Release)
}

pub(super) struct Relay {
    pub(super) target: Target,
    pub(super) proof: Proof,
    pub(super) pipe: Pipe,
    pub(super) single: Option<Single>,
    queue: Option<Box<dyn NativeQueue>>,
    lifecycle: Mutex<()>,
    stop: SyncSender<(UnixStream, Request)>,
    connections: AtomicUsize,
}
impl Relay {
    pub(super) fn verify(&self) -> Result<crate::direct_delivery::Directory> {
        let marker = &self.target.scope.marker;
        if Proof::read(marker)? != self.proof {
            return Err(INVALID.into());
        }
        self.target
            .verify(self.proof.relay, Instant::now() + TIMEOUT)
    }

    fn probe(&self) -> Result<Probe> {
        if let Some(single) = &self.single {
            self.verify()?;
            return single.probe();
        }
        self.queue.as_ref().ok_or(FAILED)?.probe(
            &self.pipe,
            self.proof.pi,
            &self.target.scope.agent,
            &|| self.verify(),
        )
    }

    fn inject(self: &Arc<Self>, request: &Request) -> Result<Value> {
        let deadline = Instant::now() + TIMEOUT;
        let id = request.message_id.as_deref().ok_or(INVALID)?;
        let reference = request.record_ref.as_deref().ok_or(INVALID)?;
        if let Some(single) = &self.single {
            if request.leader_team.is_some() {
                return Err(INVALID.into());
            }
            return single.inject(self, &request.rid, id, reference, deadline);
        }
        let d = self.verify()?;
        self.target.ready_for_input(self.proof.pi, &d)?;
        let child = request.leader_team.clone();
        let (inbox, agent) = match &child {
            Some(team) => (super::nested::inbox(&self.target, team)?, "leader"),
            None => (d, self.target.scope.agent.as_str()),
        };
        let provenance = self.target.provenance(&inbox);
        let Some(submit) =
            crate::station::send::rpc_submission(&inbox, agent, id, reference, &provenance)?
        else {
            return Ok(json!({"prior":true}));
        };
        let mut ticket = self.queue.as_ref().ok_or(FAILED)?.ticket();
        if ticket.refresh_before_submit() {
            self.probe()?;
        }
        let [prompt]: [Value; 1] = ticket
            .submit(&request.rid, &submit.text)?
            .try_into()
            .map_err(|_| FAILED)?;
        let submit = Arc::new(submit);
        let check = submit.clone();
        let owner = self.clone();
        let rid = request.rid.clone();
        let response = self.pipe.call(
            prompt,
            Some(Box::new(move || {
                owner
                    .target
                    .ready_for_input(owner.proof.pi, &owner.verify()?)?;
                if let Some(team) = &child {
                    let inbox = super::nested::inbox(&owner.target, team)?;
                    if owner.target.provenance(&inbox) != provenance {
                        return Err(INVALID.into());
                    }
                }
                if Instant::now() >= deadline || owner.pipe.frozen() {
                    return Err(FAILED.into());
                }
                check.begin(&rid)
            })),
        )?;
        self.verify().map_err(|_| "uncertain")?;
        let events = ticket.receive(&response)?;
        match events.as_slice() {
            [team_agent_contract::structured::Event::Accepted { token }]
                if token == &request.rid => {}
            [team_agent_contract::structured::Event::Rejected { token, .. }]
                if token == &request.rid =>
            {
                submit.reject()?;
                return Err("rejected".into());
            }
            _ => return Err("uncertain".into()),
        }
        let disposition = ticket.disposition(&response)?;
        submit.accept(&request.rid, &disposition)?;
        Ok(json!({"disposition":disposition}))
    }

    fn drain(&self, stream: &UnixStream, request: Request) -> Result<Option<Value>> {
        let _guard = self.lifecycle.try_lock().map_err(|_| "busy")?;
        let action = Intent::consume(&self.target, &request.rid)?;
        if action == Action::Retire {
            if !self.pipe.frozen() {
                return Err(INVALID.into());
            }
            self.target.carrier(self.proof.relay)?;
        } else {
            self.verify()?;
        }
        if action == Action::Thaw {
            self.pipe.thaw();
            return Ok(Some(Value::Null));
        }
        let discard = action == Action::Discard;
        let was_frozen = self.pipe.frozen();
        if !discard && !was_frozen && !self.probe()?.idle() {
            return Err("busy".into());
        }
        self.pipe.freeze(discard).map_err(|_| "busy")?;
        if !discard && action != Action::Retire {
            let state = self.probe();
            if !state.as_ref().is_ok_and(Probe::idle) {
                if !was_frozen {
                    self.pipe.thaw()
                }
                return Err("busy".into());
            }
            if action == Action::Freeze {
                return Ok(Some(json!(state?)));
            }
        }
        if discard {
            if let Some(queue) = &self.queue {
                queue.discard(&self.pipe);
            }
        }
        self.stop
            .try_send((stream.try_clone().map_err(|_| FAILED)?, request))
            .map_err(|_| FAILED)?;
        Ok(None)
    }

    fn serve(self: &Arc<Self>, mut stream: UnixStream) -> Result<()> {
        stream.set_read_timeout(Some(TIMEOUT)).map_err(|_| FAILED)?;
        stream
            .set_write_timeout(Some(TIMEOUT))
            .map_err(|_| FAILED)?;
        let pid = identity::peer(&stream)?;
        let birth = crate::lifecycle::carrier::birth_identity(pid).ok_or(INVALID)?;
        let mut reader = BufReader::new(stream.try_clone().map_err(|_| FAILED)?);
        let request: Request =
            serde_json::from_value(protocol::read(&mut reader, protocol::CONTROL)?)
                .map_err(|_| INVALID)?;
        if request.v != 1
            || request.target != self.target
            || request.rid.is_empty()
            || request.rid.len() > 128
            || (request.op != "inject"
                && (request.message_id.is_some()
                    || request.record_ref.is_some()
                    || request.leader_team.is_some()))
            || crate::lifecycle::carrier::birth_identity(pid).as_ref() != Some(&birth)
            || identity::peer(&stream)? != pid
        {
            return Err(INVALID.into());
        }
        self.proof.verify(&self.target.scope.marker)?;
        match request.op.as_str() {
            "attach" | "attach-kind" => {
                let with_kind = request.op == "attach-kind";
                if with_kind && self.single.is_none() {
                    return Err(INVALID.into());
                }
                let verify = || {
                    self.target
                        .verify_attach(&self.proof, Instant::now() + TIMEOUT)
                };
                verify()?;
                let (connection, start) = match self.pipe.attach(&stream, with_kind) {
                    Ok(ready) => ready,
                    Err(error) => return protocol::send(&mut stream, &reply(&request, Err(error))),
                };
                let result = (|| {
                    protocol::send(&mut stream, &reply(&request, Ok(Value::Null)))?;
                    stream.set_read_timeout(None).map_err(|_| FAILED)?;
                    start.send(()).map_err(|_| FAILED)?;
                    loop {
                        let value = protocol::read(&mut reader, protocol::MAX)?;
                        let queue = self.queue.as_ref().ok_or(INVALID)?;
                        verify()?;
                        if self.target.scope.agent != "leader" && !queue.worker_front(&value) {
                            return Err(INVALID.into());
                        }
                        let owner = self.clone();
                        self.pipe.frontend(
                            connection,
                            value,
                            Box::new(move || {
                                owner
                                    .target
                                    .verify_attach(&owner.proof, Instant::now() + TIMEOUT)
                            }),
                        )?;
                    }
                })();
                self.pipe.disconnect(connection);
                result
            }
            "drain" => {
                let mut response = reply(&request, Err(FAILED.into()));
                match self.drain(&stream, request) {
                    Ok(None) => return Ok(()),
                    Ok(Some(data)) => {
                        response["ok"] = json!(true);
                        response["data"] = data;
                        response.as_object_mut().map(|o| o.remove("error"));
                    }
                    Err(error) if error == "busy" => response["error"] = json!("busy"),
                    Err(_) => {}
                }
                protocol::send(&mut stream, &response)
            }
            op => {
                let result = match op {
                    "probe" => self.verify().and_then(|_| self.probe()).map(|p| json!(p)),
                    "inject" => self.inject(&request),
                    _ => Err(INVALID.into()),
                };
                protocol::send(&mut stream, &reply(&request, result))
            }
        }
    }
}

mod supervisor;

pub fn run(args: &[String]) -> Result<i32> {
    let [socket, generation, separator, command, tail @ ..] = args else {
        return Err(INVALID.into());
    };
    if separator != "--" {
        return Err(INVALID.into());
    }
    let marker = Marker {
        v: 1,
        socket: PathBuf::from(socket),
        generation: generation.clone(),
    };
    let (_guard, scope) = Prepared::recover(marker.clone())?;
    let d = crate::direct_delivery::directory(&scope.workspace, Some(&scope.team))
        .map_err(|_| INVALID)?;
    let target = Target::resolve(&d, &scope.agent)?;
    if target.scope != scope || target.protocol.single() || target.protocol.provider() != command {
        return Err(INVALID.into());
    }
    target.verify(std::process::id(), Instant::now() + TIMEOUT)?;
    serve_native(target, command, tail, None)
}

pub(crate) fn serve_native(
    target: Target,
    command: &str,
    tail: &[String],
    worker: Option<&crate::contract_runtime::app_server::Worker>,
) -> Result<i32> {
    let marker = target.scope.marker.clone();
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(signal, stop as *const () as libc::sighandler_t);
        }
    }
    // Bind with owner-only permissions rather than chmod a replaceable path.
    // This process is single threaded until after the child's spawn.
    let mask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(&marker.socket);
    unsafe {
        libc::umask(mask);
    }
    let listener = listener.map_err(|_| FAILED)?;
    let socket = marker.stamp()?;
    let result = (|| {
        listener.set_nonblocking(true).map_err(|_| FAILED)?;
        let mut child = Command::new(command)
            .args(tail)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| FAILED)?;
        let stderr = supervisor::drain_stderr(&mut child)?;
        let result = (|| {
            let proof = Proof::new(&marker, child.id())?;
            let path = marker.dir()?.join("proof");
            let file = identity::create(&path, &proof)?;
            let params = target.protocol.options(tail)?;
            let result = (|| {
                let params = if let Some(w) = worker {
                    w.release(&proof, &marker, &mut child, params)?
                } else {
                    params
                };
                supervisor::supervise(listener, &mut child, target, proof, params, worker)
            })();
            if marker.stamp() == Ok(socket) {
                identity::remove(&path, file);
            }
            result
        })();
        result.map_err(|error| {
            let _ = child.kill();
            let _ = child.wait();
            let Some(worker) = worker else { return error };
            let prefix = stderr.recv_timeout(std::time::Duration::from_millis(250)).unwrap_or_default();
            let detail = String::from_utf8_lossy(&prefix);
            let reason = if detail.trim().is_empty() {
                error
            } else {
                format!("{error}; stderr: {}", super::failure_reason(detail.trim()))
            };
            worker.session_failure(child.id(), &reason)
        })
    })();
    if marker.stamp() == Ok(socket) {
        identity::remove(&marker.socket, socket);
    }
    result
}
