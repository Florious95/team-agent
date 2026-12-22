//! Undo only the files and workers owned by a refused new-team launch.
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use std::rc::Rc;

use super::{spec_agent_values, LaunchReport, LifecycleError, Value};
use crate::model::paths::{encode_scope_component, runtime_dir, worker_mcp_config_path};
use crate::transport::{PaneId, PaneLiveness, SessionName, Transport};

#[derive(Default)]
pub(super) struct SpawnReceipts {
    pub(super) opened_session: bool,
    pub(super) panes: Vec<PaneId>,
    pub(super) blocked: Vec<String>,
    #[cfg(unix)]
    pub(super) native: Vec<String>,
    #[cfg(unix)]
    pub(super) rpc: std::collections::BTreeMap<String, serde_json::Value>,
}

// One-shot handoff to the synchronous public launch entry. Consume it on
// entry (before calling any transport): nested or concurrent launches never
// acquire this attempt's cleanup authority.
thread_local! {
    static NEXT_LAUNCH_RECEIPTS: Cell<Option<Rc<RefCell<SpawnReceipts>>>> = const { Cell::new(None) };
}

impl SpawnReceipts {
    pub(super) fn for_launch() -> Rc<RefCell<Self>> {
        NEXT_LAUNCH_RECEIPTS.take().unwrap_or_default()
    }
}

pub(super) struct NewTeamAttempt {
    spawns: Rc<RefCell<SpawnReceipts>>,
    state: Option<Vec<u8>>,
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    absent_dirs: BTreeSet<PathBuf>,
    fresh_contract_root: Option<PathBuf>,
}

fn previous(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl NewTeamAttempt {
    pub(super) fn capture(
        workspace: &Path,
        team: &str,
        spec: &Value,
        spec_path: &Path,
        fresh_contract_root: Option<PathBuf>,
    ) -> Result<Self, LifecycleError> {
        let persist = |e: io::Error| LifecycleError::StatePersist(e.to_string());
        let encode =
            |s| encode_scope_component(s).map_err(|e| LifecycleError::StatePersist(e.into()));
        let runtime = runtime_dir(workspace);
        let station = workspace.join(".team/station-v1").join(encode(team)?);
        let mut paths = vec![spec_path.to_owned()];
        for agent in spec_agent_values(spec) {
            let Some(id) = agent.get("id").and_then(Value::as_str) else {
                continue;
            };
            paths.push(station.join("seats").join(format!("{}.json", encode(id)?)));
            paths.push(worker_mcp_config_path(workspace, team, id));
            let provider = agent.get("provider").and_then(Value::as_str);
            if agent.get("profile").and_then(Value::as_str).is_some() {
                paths.push(runtime.join("provider-env").join(format!("{id}.env")));
                if matches!(provider, Some("claude" | "claude_code")) {
                    let dir = runtime.join("provider-config").join(id).join("claude");
                    paths.extend([dir.join("settings.json"), dir.join(".claude.json")]);
                }
            }
            if provider == Some("copilot") {
                paths.push(
                    runtime
                        .join("copilot-instructions")
                        .join(id)
                        .join("AGENTS.md"),
                );
            }
            if provider == Some("pi") {
                paths.push(super::pi_mcp::pi_seat_paths(workspace, team, id).wrapper);
            }
        }
        let mut files = Vec::new();
        let mut absent_dirs = BTreeSet::new();
        for path in paths {
            for parent in path.ancestors().skip(1).take_while(|p| !p.exists()) {
                absent_dirs.insert(parent.to_owned());
            }
            files.push((path.clone(), previous(&path).map_err(persist)?));
        }
        Ok(Self {
            spawns: Default::default(),
            state: previous(&crate::state::persist::runtime_state_path(workspace))
                .map_err(persist)?,
            files,
            absent_dirs,
            fresh_contract_root,
        })
    }

    pub(super) fn execute_attempt(
        &self,
        workspace: &Path,
        spec_path: &Path,
        transport: &dyn Transport,
    ) -> Result<LaunchReport, LifecycleError> {
        NEXT_LAUNCH_RECEIPTS.set(Some(Rc::clone(&self.spawns)));
        super::launch_with_transport_in_workspace(workspace, spec_path, false, false, false, transport)
    }

    pub(super) fn check_startup(&self) -> Result<(), LifecycleError> {
        let receipts = self.spawns.borrow();
        if !receipts.blocked.is_empty() {
            return Err(LifecycleError::RequirementUnmet(format!(
                "non_composer: no Claude composer verified for {}; inspect the running panes",
                receipts.blocked.join(", ")
            )));
        }
        Ok(())
    }

    pub(super) fn rollback(
        self,
        workspace: &Path,
        team: &str,
        session: &SessionName,
        transport: &dyn Transport,
    ) -> Result<(), String> {
        let spawns = self.spawns.borrow();
        #[cfg(unix)]
        for (id, marker) in &spawns.rpc {
            let current = crate::station::projection::target(workspace, team, id)?;
            if current
                .as_ref()
                .is_some_and(|seat| seat.launch["pi_rpc"] != *marker)
            {
                for pane in &spawns.panes {
                    let _ = transport.kill_pane(pane);
                }
                return Err(format!("seat changed during launch rollback: {team}/{id}"));
            }
        }
        #[cfg(unix)]
        for id in spawns.native.iter().rev() {
            let seat = team_agent_contract::contract::types::SeatId::new(id.clone())
                .map_err(|e| format!("{e:?}"))?;
            crate::contract_runtime::backend::stop(workspace, team, &seat)
                .map_err(|e| e.to_string())?;
        }
        if spawns.opened_session {
            if let Err(error) = transport.kill_session(session) {
                if !matches!(transport.has_session(session), Ok(false)) {
                    return Err(error.to_string());
                }
            }
        } else {
            for pane in spawns.panes.iter().rev() {
                if let Err(error) = transport.kill_pane(pane) {
                    if !matches!(transport.liveness(pane), Ok(PaneLiveness::Dead))
                        && !matches!(transport.has_session(session), Ok(false))
                    {
                        return Err(error.to_string());
                    }
                }
            }
        }
        #[cfg(unix)]
        if let Some(root) = self.fresh_contract_root.filter(|root| root.exists()) {
            crate::contract_runtime::backend::discard_refused_launch(workspace, team, &root)
                .map_err(|e| e.to_string())?;
        }
        for (path, bytes) in self.files {
            if previous(&path).map_err(|e| e.to_string())? == bytes {
                continue;
            }
            match bytes {
                Some(bytes) => fs::write(path, bytes),
                None => fs::remove_file(path),
            }
            .map_err(|e| e.to_string())?;
        }
        for dir in self.absent_dirs.iter().rev() {
            match fs::remove_dir(dir) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
                    ) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        crate::state::persist::rollback_new_team(workspace, team, self.state.as_deref())
            .map_err(|e| e.to_string())
    }
}
