//! Child lifetime, stdio ownership and bounded shutdown.
use super::*;
use std::{
    io, os::unix::process::ExitStatusExt, process::Child, sync::mpsc, thread, time::Duration,
};

pub(super) fn supervise(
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
        target.protocol.clone(),
        worker
            .map(|w| w.dialect().map_err(|e| w.session_failure(proof.pi, &e)))
            .transpose()?
            .flatten(),
    );
    let queue = target.protocol.start(&pipe, params)?;
    let single = if let Some(worker) = worker {
        if let Some(native) = &queue {
            worker.session(&native.initial(&pipe, proof.pi)?)?;
            None
        } else {
            let (session_id, model) = pipe
                .open()
                .map_err(|e| worker.session_failure(proof.pi, &e))?;
            let ready = Probe {
                session_id,
                session_file: None,
                cwd: target.scope.workspace.clone(),
                model,
                is_streaming: false,
                is_compacting: false,
                pending_message_count: 0,
                pi_pid: proof.pi,
                relay_pid: proof.relay,
            };
            worker
                .session(&ready)
                .map_err(|e| worker.session_failure(proof.pi, &e))?;
            Some(Single::new(ready, worker.leaf_launch()?.eof_grace))
        }
    } else {
        None
    };
    let (stop, finish) = mpsc::sync_channel(1);
    let relay = Arc::new(Relay {
        target,
        proof,
        pipe,
        queue,
        single,
        lifecycle: Mutex::new(()),
        stop,
        connections: AtomicUsize::new(0),
    });
    let mut draining = None;
    let mut shutdown = None;
    let mut last = Instant::now();
    let mut forced = false;
    let mut signalled = false;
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
            if !signalled
                && relay
                    .single
                    .as_ref()
                    .is_some_and(|s| at.elapsed() >= s.eof_grace.min(Duration::from_secs(2)))
            {
                signalled = true;
                // The unreaped child remains ours; never signal a process group.
                unsafe {
                    libc::kill(child.id() as i32, libc::SIGTERM);
                }
            }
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
