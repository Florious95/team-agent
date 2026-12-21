use super::{
    client::reply,
    identity::{self, Marker, Prepared, Proof, Target},
    lifecycle::{Action, Intent},
    protocol::{self, Probe, Request},
    queue::Pipe,
    Result, FAILED, INVALID, TIMEOUT,
};
use serde_json::{json, Value};
use std::io::{self, BufReader};
use std::os::unix::{
    net::{UnixListener, UnixStream},
    process::ExitStatusExt,
};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, SyncSender},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Release)
}

struct Relay {
    target: Target,
    proof: Proof,
    pipe: Pipe,
    codex: Option<crate::codex_app_server::Conversation>,
    lifecycle: Mutex<()>,
    stop: SyncSender<(UnixStream, Request)>,
    connections: AtomicUsize,
}
impl Relay {
    fn verify(&self) -> Result<crate::direct_delivery::Directory> {
        let marker = &self.target.scope.marker;
        if Proof::read(marker)? != self.proof {
            return Err(INVALID.into());
        }
        self.target
            .verify(self.proof.relay, Instant::now() + TIMEOUT)
    }

    fn probe(&self) -> Result<Probe> {
        if let Some(codex) = &self.codex {
            let probe = codex.probe(&self.pipe, self.proof.pi)?;
            self.verify()?;
            return Ok(probe);
        }
        crate::pi_rpc::read_state(&self.pipe, self.proof.pi, &self.target.scope.agent, || {
            self.verify()
        })
    }

    fn inject(self: &Arc<Self>, request: &Request) -> Result<Value> {
        let deadline = Instant::now() + TIMEOUT;
        let d = self.verify()?;
        let id = request.message_id.as_deref().ok_or(INVALID)?;
        let reference = request.record_ref.as_deref().ok_or(INVALID)?;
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
        let prompt = match &self.codex {
            Some(codex) => {
                // Reconfirm the writable thread/session and cwd, not idle state.
                // Pi owns its follow-up queue; never wait for get_state before writing.
                self.probe()?;
                codex.follow_up(&submit.text, &request.rid)
            }
            None => crate::pi_rpc::follow_up(&submit.text),
        };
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
        let disposition = if self.codex.is_some() {
            if response.get("error").is_some() {
                submit.reject()?;
                return Err("rejected".into());
            }
            if !crate::codex_app_server::queued(&response, &request.rid) {
                return Err("uncertain".into());
            }
            "queued"
        } else {
            if response["success"] == false {
                submit.reject()?;
                return Err("rejected".into());
            }
            crate::pi_rpc::disposition(&response).ok_or("uncertain")?
        };
        submit.accept(&request.rid, disposition)?;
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
        if discard && self.codex.is_none() {
            crate::pi_rpc::discard(&self.pipe);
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
            "attach" => {
                let verify = || {
                    self.target
                        .verify_attach(&self.proof, Instant::now() + TIMEOUT)
                };
                verify()?;
                let (connection, start) = match self.pipe.attach(&stream) {
                    Ok(ready) => ready,
                    Err(error) => return protocol::send(&mut stream, &reply(&request, Err(error))),
                };
                let result = (|| {
                    protocol::send(&mut stream, &reply(&request, Ok(Value::Null)))?;
                    stream.set_read_timeout(None).map_err(|_| FAILED)?;
                    start.send(()).map_err(|_| FAILED)?;
                    loop {
                        let value = protocol::read(&mut reader, protocol::MAX)?;
                        verify()?;
                        if self.target.codex
                            && self.target.scope.agent != "leader"
                            && value["method"] != "thread/read"
                        {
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

fn supervise(
    listener: UnixListener,
    child: &mut Child,
    target: Target,
    proof: Proof,
    params: Value,
    worker: Option<&crate::contract_runtime::app_server::Worker>,
) -> Result<i32> {
    let stderr = child.stderr.take().ok_or(FAILED)?;
    thread::spawn(move || {
        let _ = io::copy(&mut BufReader::new(stderr), &mut io::sink());
    });
    let pipe = Pipe::start(
        child.stdin.take().ok_or(FAILED)?,
        child.stdout.take().ok_or(FAILED)?,
        identity::nonce()?,
        target.codex,
    );
    let codex = if target.codex {
        let conversation = crate::codex_app_server::Conversation::open(&pipe, params)?;
        if let Some(worker) = worker {
            worker.session(&conversation.probe(&pipe, proof.pi)?)?;
        }
        Some(conversation)
    } else {
        None
    };
    let (stop, finish) = mpsc::sync_channel(1);
    let relay = Arc::new(Relay {
        target,
        proof,
        pipe,
        codex,
        lifecycle: Mutex::new(()),
        stop,
        connections: AtomicUsize::new(0),
    });
    let mut draining = None;
    let mut shutdown = None;
    let mut last = Instant::now();
    let mut forced = false;
    let capturing = Arc::new(AtomicBool::new(false));
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| FAILED)? {
            break status;
        }
        if shutdown.is_none() {
            draining = finish.try_recv().ok();
            if draining.is_some() || STOP.load(Ordering::Acquire) || relay.pipe.failed() {
                relay.pipe.close();
                shutdown = Some(Instant::now());
            } else if last.elapsed() >= Duration::from_secs(1) {
                last = Instant::now();
                let marker = &relay.target.scope.marker;
                if relay.proof.verify(marker).is_err()
                    || relay.target.carrier(relay.proof.relay).is_err()
                {
                    relay.pipe.close();
                } else if relay.pipe.attached()
                    && relay
                        .target
                        .verify_attach(&relay.proof, Instant::now() + Duration::from_secs(1))
                        .is_err()
                {
                    // Never leak incremental events to a superseded client.
                    relay.pipe.detach();
                }
            }
        }
        if shutdown.is_none()
            && relay.target.scope.agent != "leader"
            && !relay.pipe.frozen()
            && !capturing.load(Ordering::Acquire)
            && relay.pipe.take_capture()
        {
            let busy = capturing.clone();
            busy.store(true, Ordering::Release);
            let target = relay.target.clone();
            thread::spawn(move || {
                if let Ok(d) = target.current() {
                    let _ = crate::provider::session::capture::observe_physical_delivery(
                        &d.workspace,
                        d.team.as_deref(),
                        &d.state,
                        "",
                        &target.scope.agent,
                    );
                }
                busy.store(false, Ordering::Release);
            });
        }
        if let Some(at) = shutdown {
            if at.elapsed() > Duration::from_secs(3) && !forced {
                forced = true;
                child.kill().map_err(|_| FAILED)?;
            }
            if at.elapsed() > Duration::from_secs(6) {
                return Err(FAILED.into());
            }
        } else {
            match listener.accept() {
                Ok((stream, _)) if relay.connections.load(Ordering::Acquire) < 32 => {
                    // Darwin inherits O_NONBLOCK from the listener; timeouts do not clear it.
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    relay.connections.fetch_add(1, Ordering::AcqRel);
                    let relay = relay.clone();
                    thread::spawn(move || {
                        let _ = relay.serve(stream);
                        relay.connections.fetch_sub(1, Ordering::AcqRel);
                    });
                    continue;
                }
                Ok(_) => {}
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(FAILED.into()),
            }
        }
        thread::sleep(Duration::from_millis(10));
    };
    relay.pipe.close();
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    if let Some((mut stream, request)) = draining {
        let result = if forced {
            Err(FAILED.into())
        } else {
            Ok(json!({"exit_code":code}))
        };
        let _ = protocol::send(&mut stream, &reply(&request, result));
    }
    Ok(code)
}

pub fn run(args: &[String]) -> Result<i32> {
    let [socket, generation, separator, command, tail @ ..] = args else {
        return Err(INVALID.into());
    };
    if separator != "--" || !matches!(command.as_str(), "pi" | "codex") {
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
    if target.scope != scope || target.codex != (command == "codex") {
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
        let result = (|| {
            let proof = Proof::new(&marker, child.id())?;
            let path = marker.dir()?.join("proof");
            let file = identity::create(&path, &proof)?;
            let params = if target.codex {
                crate::codex_app_server::thread_options(tail)?
            } else {
                Value::Null
            };
            let result = (|| {
                let params = if let Some(w) = worker {
                    w.release(&proof, &marker, params)?
                } else {
                    params
                };
                supervise(listener, &mut child, target, proof, params, worker)
            })();
            if marker.stamp() == Ok(socket) {
                identity::remove(&path, file);
            }
            result
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    })();
    if marker.stamp() == Ok(socket) {
        identity::remove(&marker.socket, socket);
    }
    result
}
