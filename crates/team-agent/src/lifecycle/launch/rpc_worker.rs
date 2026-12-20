//! A worker's relay is prepared before staging, but cannot run until its
//! station, runtime row and actual tmux carrier agree on one generation.
use crate::lifecycle::{carrier, LifecycleError};
use crate::pi_rpc::{self, Client, Marker, Prepared, Probe};
use crate::transport::{PaneId, SessionName, Transport};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const UNVERIFIED: &str = "pi_rpc: worker identity not verified";

pub(crate) fn stage(
    workspace: &Path,
    team: &str,
    id: &str,
    args: &[String],
    argv: &mut Vec<String>,
) -> Result<Option<Arc<Prepared>>, LifecycleError> {
    if !crate::pi_args::validate(args).map_err(LifecycleError::Provider)? {
        return Ok(None);
    }
    let prepared = pi_rpc::prepare(workspace, team, id).map_err(LifecycleError::Provider)?;
    prepared.wrap(argv).map_err(LifecycleError::Provider)?;
    Ok(Some(Arc::new(prepared)))
}

fn verify_station(workspace: &Path, team: &str, id: &str, row: &Value) -> Result<(), String> {
    let seat = crate::station::projection::target(workspace, team, id)?.ok_or(UNVERIFIED)?;
    let endpoint = seat.endpoint.as_ref().ok_or(UNVERIFIED)?;
    if seat.phase != "ready"
        || seat.desired != "running"
        || row["station_instance_id"] != seat.instance_id
        || endpoint["binding"] != seat.instance_id
        || ["pane_id", "pane_pid", "pane_birth_identity", "pi_rpc"]
            .iter()
            .any(|&key| row[key].is_null() || endpoint[key] != row[key])
    {
        return Err(UNVERIFIED.into());
    }
    Ok(())
}

fn published(
    workspace: &Path,
    team: &str,
    id: &str,
    pane: &str,
    marker: &Marker,
) -> Result<Value, String> {
    let scope =
        crate::state::projection::resolve_runtime_team_scope_readonly(workspace, Some(team))
            .map_err(|e| e.to_string())?;
    let row = &scope.state["agents"][id];
    if row["pane_id"] != pane
        || row["pi_rpc"] != json!(marker)
        || row["status"] != "running"
        || row["explicit_stop"] == true
        || !row["pi_editor_generation"].is_null()
        || !crate::pi_args::validate(&crate::pi_args::from_row(row)?)?
    {
        return Err(UNVERIFIED.into());
    }
    verify_station(workspace, team, id, row)?;
    if carrier_exited(workspace, team, &scope.state, row)? {
        return Err(UNVERIFIED.into());
    }
    Ok(row.clone())
}

fn carrier_exited(
    workspace: &Path,
    team: &str,
    state: &Value,
    row: &Value,
) -> Result<bool, String> {
    let pid = carrier::pane_pid(row).ok_or(UNVERIFIED)?;
    let pane = row["pane_id"].as_str().ok_or(UNVERIFIED)?;
    let session = state["session_name"].as_str().ok_or(UNVERIFIED)?;
    let generation = crate::state::projection::session_generation(state).ok_or(UNVERIFIED)?;
    let socket = crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(row))
        .or_else(|| crate::tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(state)))
        .ok_or(UNVERIFIED)?
        .0;
    let transport = crate::transport_factory::bounded_endpoint_transport(
        &socket,
        Instant::now() + Duration::from_secs(3),
    );
    let owner = transport
        .session_owner(&SessionName::new(session))
        .map_err(|_| UNVERIFIED)?
        .ok_or(UNVERIFIED)?;
    if owner.team != team
        || owner.generation != generation
        || Path::new(&owner.workspace)
            .canonicalize()
            .map_err(|_| UNVERIFIED)?
            != workspace.canonicalize().map_err(|_| UNVERIFIED)?
        || row["pane_birth_identity"].as_str()
            != Some(carrier::birth_identity(pid).ok_or(UNVERIFIED)?.as_str())
        || !transport
            .list_targets()
            .map_err(|_| UNVERIFIED)?
            .iter()
            .any(|p| {
                p.session.as_str() == session
                    && p.pane_id.as_str() == pane
                    && p.pane_pid == Some(pid)
                    && p.window_name.as_ref().map(|w| w.as_str()) == row["window"].as_str()
            })
    {
        return Err(UNVERIFIED.into());
    }
    transport
        .provider_exit_status(&PaneId::new(pane))
        .map(|status| status.is_some())
        .map_err(|_| UNVERIFIED.into())
}

pub(crate) fn client(
    workspace: &Path,
    team: &str,
    id: &str,
    row: &Value,
) -> Result<Client, String> {
    live_client(workspace, team, id, row)?.ok_or_else(|| UNVERIFIED.into())
}

// None means a positively identified supervisor with an exit receipt.
// A missing socket or a probe timeout is never such evidence.
fn live_client(
    workspace: &Path,
    team: &str,
    id: &str,
    row: &Value,
) -> Result<Option<Client>, String> {
    let directory = crate::direct_delivery::directory(workspace, Some(team))?;
    let current = &directory.state["agents"][id];
    if row["pi_rpc"] != current["pi_rpc"]
        || row["station_instance_id"] != current["station_instance_id"]
    {
        return Err(UNVERIFIED.into());
    }
    verify_station(workspace, team, id, row)?;
    if carrier_exited(workspace, team, &directory.state, row)? {
        return Ok(None);
    }
    Client::resolve(&directory, id).map(Some)
}

pub(crate) fn probe(workspace: &Path, team: &str, id: &str, row: &Value) -> Result<Probe, String> {
    let probe = client(workspace, team, id, row)?.probe()?;
    verify_state(row, &probe)?;
    Ok(probe)
}

fn verify_state(row: &Value, probe: &Probe) -> Result<(), String> {
    let cwd = Path::new(row["spawn_cwd"].as_str().ok_or(UNVERIFIED)?);
    let expected = row["session_id"]
        .as_str()
        .or_else(|| row["_pending_session_id"].as_str());
    if expected != Some(&probe.session_id)
        || cwd.canonicalize().map_err(|_| UNVERIFIED)? != probe.cwd
        || row["rollout_path"]
            .as_str()
            .is_some_and(|p| probe.session_file.as_deref() != Some(Path::new(p)))
    {
        return Err("pi_rpc: unexpected Pi session or cwd".into());
    }
    Ok(())
}

pub(crate) fn release(
    workspace: &Path,
    team: &str,
    id: &str,
    pane: &str,
    marker: &Marker,
    channel: &str,
    transport: &dyn Transport,
) -> Result<(), LifecycleError> {
    let row = published(workspace, team, id, pane, marker).map_err(LifecycleError::StatePersist)?;
    transport
        .publish_worker(channel)
        .map_err(|e| LifecycleError::Transport(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let pane = PaneId::new(pane);
    // A last slow probe cannot borrow another RPC timeout from the launch
    // budget. The background operation is read-only and pinned to this marker.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let scope = (
        workspace.to_owned(),
        team.to_owned(),
        id.to_owned(),
        marker.clone(),
    );
    std::thread::spawn(move || {
        let (workspace, team, id, marker) = scope;
        while Instant::now() < deadline {
            if let Ok(client) = pi_rpc::connect(&workspace, &team, &id) {
                if client.marker() != &marker {
                    break;
                }
                if let Ok(probe) = client.ready() {
                    let _ = tx.send(probe);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(state) => {
                verify_state(&row, &state).map_err(LifecycleError::RequirementUnmet)?;
                if row["model"]
                    .as_str()
                    .is_some_and(|model| state.model.as_deref() != Some(model))
                {
                    return Err(LifecycleError::RequirementUnmet(
                        "pi_rpc: unexpected launch model".into(),
                    ));
                }
                return verify_station(workspace, team, id, &row)
                    .map_err(LifecycleError::RequirementUnmet);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) => {}
        }
        if matches!(transport.provider_exit_status(&pane), Ok(Some(_)))
            || matches!(
                transport.liveness(&pane),
                Ok(crate::transport::PaneLiveness::Dead)
            )
            || !carrier::pane_pid(&row).is_some_and(|pid| {
                carrier::observe(&row, pid).state == carrier::CarrierState::Possible
            })
        {
            break;
        }
    }
    Err(LifecycleError::RequirementUnmet(format!(
        "pi_rpc: {team}/{id} session and scoped tools handshake not verified"
    )))
}

fn audit(
    workspace: &Path,
    team: &str,
    id: &str,
    row: &Value,
    transport: &dyn Transport,
    reason: &str,
) -> Result<(), String> {
    let pane = row["pane_id"].as_str().ok_or(UNVERIFIED)?;
    crate::kill_audit::pre_kill_audit_scoped(
        &crate::event_log::EventLog::new(workspace),
        transport,
        "pi_rpc.worker",
        "drain",
        &[pane.to_owned()],
        workspace,
        Some(team),
        row["pi_rpc"]["generation"].as_str(),
        "session_marker+station_instance+carrier_birth",
        &format!("{reason} {id}"),
    )
    .map_err(|e| format!("pi_rpc: pre-drain audit failed: {e}"))
}

pub(crate) fn drain(
    workspace: &Path,
    team: &str,
    id: &str,
    row: &mut Value,
    transport: &dyn Transport,
    discard: bool,
) -> Result<(), String> {
    let Some(client) = live_client(workspace, team, id, row)? else {
        return Ok(());
    };
    audit(workspace, team, id, row, transport, "stop")?;
    let state = if discard {
        client.probe()?
    } else {
        client.freeze()?
    };
    let result = (|| {
        verify_state(row, &state)?;
        crate::session_capture::capture_before_stop(row, &state);
        if !discard
            && row["session_id"].is_null()
            && (row["first_send_at"].is_string()
                || row["last_result_at"].is_string()
                || row["task_prompt_delivered"] == true)
        {
            return Err("pi_rpc: interacted session has no verified backing".into());
        }
        client.drain(discard && !state.idle())?;
        // Pi can flush its first durable record only as stdin closes.
        crate::session_capture::capture_before_stop(row, &state);
        // Give the relay time to remove its socket before the existing
        // supervisor/process-tree cleanup runs.
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(250)
            && !crate::platform::process::pid_has_exited(state.relay_pid)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();
    if result.is_err() && !discard {
        let _ = client.thaw();
    }
    result
}

/// The pinned old client is the only retirement authority after publication.
/// On a refused batch, restore the original station and row before Drop thaws.
pub(crate) struct Frozen {
    client: Option<Client>,
    state: Probe,
}

impl Frozen {
    pub(crate) fn acquire(
        workspace: &Path,
        team: &str,
        id: &str,
        row: &Value,
        transport: &dyn Transport,
    ) -> Result<Option<Self>, String> {
        let Some(client) = live_client(workspace, team, id, row)? else {
            return Ok(None);
        };
        audit(
            workspace,
            team,
            id,
            row,
            transport,
            "freeze for replacement",
        )?;
        let state = client.freeze()?;
        let guard = Self {
            client: Some(client),
            state,
        };
        verify_state(row, &guard.state)?;
        if !guard.state.idle() {
            return Err("pi_rpc: session has pending activity".into());
        }
        let current = crate::direct_delivery::directory(workspace, Some(team))?;
        let now = &current.state["agents"][id];
        if [
            "station_instance_id",
            "pi_rpc",
            "session_id",
            "rollout_path",
            "first_send_at",
            "last_result_at",
        ]
        .iter()
        .any(|&key| row[key] != now[key])
            || (row["session_id"].is_null()
                && guard
                    .state
                    .session_file
                    .as_ref()
                    .is_some_and(|p| p.exists()))
        {
            return Err("pi_rpc: history changed during restart preparation; retry".into());
        }
        Ok(Some(guard))
    }

    pub(crate) fn verify_replacement(
        &self,
        workspace: &Path,
        team: &str,
        id: &str,
        row: &Value,
    ) -> Result<(), String> {
        if !pi_rpc::selected(row) {
            return Ok(());
        }
        let new = probe(workspace, team, id, row)?;
        let old = self.client.as_ref().ok_or(UNVERIFIED)?;
        if row["pi_rpc"]["generation"] == old.marker().generation
            || new.pi_pid == self.state.pi_pid
            || new.relay_pid == self.state.relay_pid
            || (row["session_id"].is_string()
                && (new.session_id != self.state.session_id
                    || new.session_file != self.state.session_file))
        {
            return Err("pi_rpc: replacement generation not verified".into());
        }
        Ok(())
    }

    pub(crate) fn retire(
        &mut self,
        workspace: &Path,
        row: &Value,
        transport: &dyn Transport,
    ) -> Result<(), String> {
        let pane = PaneId::new(row["pane_id"].as_str().ok_or(UNVERIFIED)?);
        let pid = carrier::pane_pid(row).ok_or(UNVERIFIED)?;
        self.client.take().ok_or(UNVERIFIED)?.retire()?;
        // The old pane may still be held by a supervisor after Pi exited.
        let start = Instant::now();
        let mut killed = false;
        while start.elapsed() < Duration::from_millis(1500) {
            let observed = carrier::observe(row, pid);
            if observed.state.gone() && matches!(transport.has_pane(&pane), Ok(Some(false))) {
                return Ok(());
            }
            if !killed
                && start.elapsed() >= Duration::from_millis(200)
                && observed.state == carrier::CarrierState::Possible
                && transport.list_targets().is_ok_and(|panes| {
                    panes
                        .iter()
                        .any(|p| p.pane_id == pane && p.pane_pid == Some(pid))
                })
            {
                crate::kill_audit::kill_seat_target(
                    workspace,
                    transport,
                    "restart.pi_rpc",
                    &crate::transport::Target::Pane(pane.clone()),
                )
                .map_err(|e| e.to_string())?;
                killed = true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("pi_rpc: old generation retirement unverified".into())
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        if let Some(client) = &self.client {
            let _ = client.thaw();
        }
    }
}

pub(crate) fn activity(state: &Probe) -> &'static str {
    if state.is_streaming || state.is_compacting {
        "working"
    } else {
        "idle"
    }
}
