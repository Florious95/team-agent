//! Workspace-owned submit runtime. One directly launched owner reaps and, on
//! interruption, replaces its executor. Neither process lives past the queue.
use super::*;

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::platform::{argv::argv_tokens, reaper};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use team_agent_contract::host::process::{sample_spawn_birth, ProcessState};

    #[derive(Serialize, Deserialize)]
    struct Process { pid: u32, birth: String }
    impl Process {
        fn capture(pid: u32) -> Result<Self, String> {
            Ok(Self { pid, birth: reaper::current_birth(pid).ok_or("cannot pin submit runtime birth")? })
        }
        fn live(&self) -> bool {
            matches!(sample_spawn_birth(self.pid, Some(&self.birth)), ProcessState::Alive)
        }
        fn scoped(&self, store: &Store, verb: &str) -> bool {
            self.live() && argv_tokens(self.pid).is_some_and(|args| args.get(1..).is_some_and(|args|
                args == [verb, "--workspace", &*store.workspace.to_string_lossy(), "--team", &store.team]))
        }
        fn reap(&self, store: &Store, verb: &str) -> Result<(), String> {
            if !self.live() { return Ok(()); }
            let report = reaper::verified_tree(self.pid, &store.workspace, "stop-submit-runtime",
                "scoped submit runtime argv and registered process birth",
                || self.scoped(store, verb), |_| true, |pid| !crate::platform::process::pid_is_alive(pid));
            if self.live() || report.is_some_and(|r| r.audit_failed || !r.survivors.is_empty()) {
                Err("could not reclaim owned submit runtime".into())
            } else { Ok(()) }
        }
    }

    #[derive(Serialize, Deserialize)]
    struct Lease { owner: Process, executor: Option<Process> }
    impl Lease {
        fn path(store: &Store) -> PathBuf { store.root.join("owner.json") }
        fn read(store: &Store) -> Result<Option<Self>, String> {
            seat_store::read_json(&Self::path(store), 4096)?.map(serde_json::from_value)
                .transpose().map_err(|e| e.to_string())
        }
        fn write(&self, store: &Store) -> Result<(), String> {
            seat_store::write_json(&Self::path(store), &serde_json::to_value(self).map_err(|e| e.to_string())?, 4096)
        }
        fn remove(store: &Store) -> Result<(), String> {
            fs::remove_file(Self::path(store)).map_err(|e| e.to_string())?;
            seat_store::sync_directory(&store.root)
        }
    }

    fn spawn(store: &Store, verb: &str) -> Result<Child, String> {
        let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        cmd.env_remove("TMUX").env_remove("TMUX_PANE");
    crate::layout::worker_env::scrub_command(&mut cmd);
        cmd.arg(verb).arg("--workspace").arg(&store.workspace).arg("--team").arg(&store.team)
            .current_dir(&store.workspace).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if verb == "submit-owner" {
            // The sender's terminal/session must not own this runtime. setsid is
            // async-signal-safe; exec still happens as the sender, not a GUI service.
            unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }); }
        }
        cmd.spawn().map_err(|e| format!("cannot start {verb}: {e}"))
    }
    fn register(child: &mut Child, publish: impl FnOnce(Process) -> Result<(), String>) -> Result<(), String> {
        let result = Process::capture(child.id()).and_then(publish);
        if result.is_err() {
            // This is our just-spawned, not yet admitted child handle.
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    /// Called under activation. The child must acquire that same lock and
    /// match the published lease before doing anything.
    pub(super) fn activate(store: &Store) -> Result<(), String> {
        let prior = Lease::read(store)?;
        if let Some(lease) = &prior {
            if lease.owner.scoped(store, "submit-owner") { return Ok(()); }
            if lease.owner.live() { return Err("submit owner scope mismatch".into()); }
        }
        let mut child = spawn(store, "submit-owner")?;
        register(&mut child, |owner| Lease { owner, executor: prior.and_then(|p| p.executor) }.write(store))?;
        // Long-lived senders (MCP) must reap their child too. This waits for an
        // owned PID outside the send path, never for an individual ticket timer.
        std::thread::spawn(move || { let _ = child.wait(); });
        Ok(())
    }

    pub(super) fn retire(store: &Store) -> Result<(), String> {
        if let Some(lease) = Lease::read(store)? {
            lease.owner.reap(store, "submit-owner")?;
            // Also covers the owner itself having died first.
            if let Some(executor) = lease.executor { executor.reap(store, "submit-executor")?; }
            Lease::remove(store)?;
            runtime::remove_submit_socket(store)?;
        }
        Ok(())
    }

    pub(super) fn supervise(store: Store) -> Result<(), String> {
        loop {
            let child = {
                let _activation = store.lock("activation")?;
                let Some(mut lease) = Lease::read(&store)? else { return Ok(()); };
                if lease.owner.pid != std::process::id() || !lease.owner.live() { return Ok(()); }
                let pending = store.entries()?.into_iter().any(|(_, entry)| entry.is_ok_and(|j| j.status == "active"));
                if !pending {
                    Lease::remove(&store)?;
                    return Ok(());
                }
                // If an earlier owner died, its surviving executor is still fenced
                // by its birth and record lock. Recovery is never done by the sender.
                if let Some(previous) = &lease.executor { previous.reap(&store, "submit-executor")?; }
                match spawn(&store, "submit-executor") {
                    Ok(mut child) => {
                        register(&mut child, |process| { lease.executor = Some(process); lease.write(&store) })
                            .ok().map(|()| child)
                    }
                    // The binary can be replaced/unlinked after owner admission.
                    // This process already has the executor image; don't strand jobs.
                    Err(_) => None,
                }
            };
            // No periodic process or filesystem polling. An executor crash
            // releases its locks; its replacement sees the durable Enter intent.
            let completed = match child {
                Some(mut child) => child.wait().map_err(|e| e.to_string())?.success(),
                None => runtime::execute_submits(store.clone()).is_ok(),
            };
            if !completed {
                // If the executor startup itself fails repeatedly, close expired
                // tickets here rather than leaving a scheduled record/respawn loop.
                for (id, entry) in store.entries()? {
                    if entry.is_ok_and(|j| j.due().is_ok_and(|d| d + Duration::seconds(30) <= Utc::now())) {
                        store.fire(&id)?;
                    }
                }
                std::thread::sleep(StdDuration::from_millis(100));
            }
        }
    }
    pub(super) fn registered(store: &Store, pid: u32, verb: &str) -> bool {
        Lease::read(store).ok().flatten().is_some_and(|lease| {
            (if verb == "submit-owner" { Some(lease.owner) } else { lease.executor })
                .is_some_and(|p| p.pid == pid && p.live())
        })
    }
    pub(super) fn execute(store: Store) -> Result<(), String> {
        {
            let _activation = store.lock("activation")?;
            let lease = Lease::read(&store)?.ok_or("missing submit runtime lease")?;
            if !lease.executor.is_some_and(|p| p.pid == std::process::id() && p.live()) {
                return Err("submit executor lease mismatch".into());
            }
        }
        runtime::execute_submits(store)
    }
}

/// Recognize an exact internal argv, not a role name appearing in user text.
pub(crate) fn registered_submit_runtime(workspace: &Path, pid: u32, args: &[String]) -> Option<bool> {
    let [_, verb, ws_flag, ws, team_flag, team] = args else { return None; };
    if !matches!(verb.as_str(), "submit-owner" | "submit-executor") || ws_flag != "--workspace"
        || team_flag != "--team" || Path::new(ws) != workspace { return None; }
    #[cfg(unix)] { Some(Store::submits(workspace, team).is_ok_and(|s| unix::registered(&s, pid, verb))) }
    #[cfg(not(unix))] { let _ = (pid, team); Some(false) }
}
pub(super) fn activate(store: &Store) -> Result<(), String> {
    #[cfg(unix)] { unix::activate(store) }
    #[cfg(not(unix))] { let _ = store; Err("tmux submit runtime unsupported".into()) }
}
pub(super) fn retire(store: &Store) -> Result<(), String> {
    #[cfg(unix)] { unix::retire(store) }
    #[cfg(not(unix))] { let _ = store; Ok(()) }
}
pub fn run_submit_owner(workspace: &Path, team: &str) -> Result<(), String> {
    #[cfg(unix)] { unix::supervise(Store::submits(workspace, team)?) }
    #[cfg(not(unix))] { let _ = (workspace, team); Err("tmux submit runtime unsupported".into()) }
}
pub fn run_submit_executor(workspace: &Path, team: &str) -> Result<(), String> {
    #[cfg(unix)] { unix::execute(Store::submits(workspace, team)?) }
    #[cfg(not(unix))] { let _ = (workspace, team); Err("tmux submit runtime unsupported".into()) }
}
