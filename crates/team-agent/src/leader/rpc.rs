//! A managed leader has two lifetimes: the tmux-hosted relay owns the lease;
//! the launching process is just its first (optional) JSONL client.
use super::{LeaderStartRoute, ManagedClientAttachMode, Provider};
use crate::leader::{lease::InceptionRegistryPublication, registry};
use crate::lifecycle::carrier;
use crate::pi_rpc::{self, Client, Marker};
use crate::state::{
    persist,
    repository::{StateRepository, StateWriteIntent},
};
use crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY;
use crate::transport::{PaneInfo, SpawnResult, Transport};
use serde_json::{json, Value};
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};

#[path = "external.rs"]
pub(crate) mod external;
#[path = "process.rs"]
pub(crate) mod process;

const UNVERIFIED: &str = "pi_rpc: leader publication not verified";

pub(crate) fn exit(result: Result<i32, String>) -> ! {
    std::process::exit(result.unwrap_or_else(|error| {
        let safe = crate::redaction::redact_external_text(&error);
        eprintln!("{}", safe.chars().take(256).collect::<String>());
        1
    }))
}

// These are lifetime facts, not window titles, command names or Pi's native id.
const ANCHOR: &[&str] = &[
    "provider",
    "pane_id",
    "pane_pid",
    "pane_birth_identity",
    "tmux_socket",
    "binding_nonce",
    "nonce",
    "leader_session_uuid",
    "owner_epoch",
    "pi_rpc_team",
];

pub(crate) fn anchor_owner(owner: &mut Value, receiver: &Value) {
    for &key in ANCHOR {
        owner[key] = receiver[key].clone();
    }
    for key in [
        "pi_rpc_mode",
        "pi_rpc",
        "codex_app_server",
        "nested_worker",
        "native_session",
    ] {
        if let Some(value) = receiver.get(key) {
            owner[key] = value.clone();
        }
    }
}

pub(crate) fn same_anchor(left: &Value, right: &Value) -> bool {
    if left["host"].is_string() || right["host"].is_string() {
        return process::same(left, right);
    }
    crate::structured::marker(left).is_object()
        && crate::structured::marker(left) == crate::structured::marker(right)
        && left["nested_worker"] == right["nested_worker"]
        && ANCHOR
            .iter()
            .all(|&key| !left[key].is_null() && left[key] == right[key])
}

pub(crate) fn valid(state: &Value, team: &str, receiver: &Value) -> bool {
    if receiver["host"].is_string() {
        return process::valid(state, team, receiver);
    }
    ((receiver["provider"] == "pi" && receiver["pi_rpc_mode"] == true)
        || (receiver["provider"] == "codex" && receiver["codex_app_server"].is_object()))
        && receiver["status"] == "attached"
        && if receiver.get("nested_worker").is_some() {
            receiver["mode"] == "structured" && receiver["transport_kind"] == "structured"
        } else {
            receiver["mode"] == "direct_tmux"
        }
        && receiver["pi_rpc_team"] == team
        && receiver["owner_epoch"]
            .as_u64()
            .is_some_and(|epoch| epoch > 0)
        && receiver["nonce"].as_str().is_some_and(|n| !n.is_empty())
        && receiver["nonce"] == receiver["binding_nonce"]
        && receiver["owner_epoch"] == state["owner_epoch"]
        && same_anchor(&state["team_owner"], receiver)
}

pub(crate) fn matches_entry(entry: &registry::LeaderRegistryEntry, receiver: &Value) -> bool {
    if receiver["host"].is_string() || receiver.get("nested_worker").is_some() {
        return entry.status == "attached"
            && entry.channel == *receiver
            && entry.team_key == receiver["pi_rpc_team"]
            && entry.transport_kind == receiver["transport_kind"]
            && entry.owner_epoch == receiver["owner_epoch"]
            && entry.workspace_hash == registry::workspace_hash(&entry.workspace);
    }
    entry.status == "attached"
        && entry.transport_kind == "direct_tmux"
        && entry.channel["status"] == "attached"
        && entry.channel["mode"] == "direct_tmux"
        && receiver["pi_rpc_team"] == entry.team_key
        && receiver["owner_epoch"] == entry.owner_epoch
        && entry.workspace_hash == registry::workspace_hash(&entry.workspace)
        && same_anchor(&entry.channel, receiver)
}

pub(crate) fn probe(workspace: &Path, receiver: &Value) -> Result<u32, String> {
    let team = receiver["pi_rpc_team"].as_str().ok_or(UNVERIFIED)?;
    let d = crate::direct_delivery::directory(workspace, Some(team))?;
    if d.team.as_deref() != Some(team)
        || !valid(&d.state, team, receiver)
        || !same_anchor(&d.state["leader_receiver"], receiver)
    {
        return Err(UNVERIFIED.into());
    }
    Client::delivery(&d, "leader")?.leader_pid()
}

pub(crate) fn verify_caller(workspace: &Path, team: &str, receiver: &Value) -> Result<(), String> {
    if receiver["pi_rpc_team"] != team {
        return Err(UNVERIFIED.into());
    }
    if receiver.get("host").is_some() {
        return (process::live(workspace, receiver)
            && process::native(receiver, &crate::state::caller::ancestors()))
        .then_some(())
        .ok_or_else(|| UNVERIFIED.into());
    }
    let pi = probe(workspace, receiver)?;
    let mut pid = std::process::id();
    for _ in 0..64 {
        if pid == pi {
            return Ok(());
        }
        pid = crate::platform::argv::parent_pid(pid)
            .filter(|pid| *pid > 1)
            .ok_or(UNVERIFIED)?;
    }
    Err(UNVERIFIED.into())
}

// Shutdown releases the receiver, not the owner. Its immutable launch anchor
// can only be reused by the same logical session on the same carrier.
pub(crate) fn retained_metadata(owner: &Value) -> Value {
    let mut metadata = json!({});
    for key in [
        "nonce",
        "pi_rpc_mode",
        "pi_rpc_team",
        "pi_rpc",
        "codex_app_server",
        "native_session",
    ] {
        if let Some(value) = owner.get(key) {
            metadata[key] = value.clone();
        }
    }
    metadata
}

pub(crate) fn verify_retained(
    workspace: &Path,
    team: &str,
    state: &Value,
    owner: &Value,
) -> Result<(), String> {
    let row = &state["teams"][team];
    let receiver = &row["leader_receiver"];
    if !same_anchor(owner, receiver) || !valid(row, team, receiver) {
        return Err(UNVERIFIED.into());
    }
    // Check the existing relay/Pi lifetime proof before restoring the receiver.
    // A full probe requires the receiver to be canonical, so follows the CAS.
    let mut directory = crate::direct_delivery::directory(workspace, Some(team))?;
    directory.state = row.clone();
    Client::resolve(&directory, "leader").map(|_| ())
}

pub(crate) fn verify_renewal(
    workspace: &Path,
    team: &str,
    row: &Value,
    owner: &Value,
) -> Result<(), String> {
    let receiver = &row["leader_receiver"];
    if verify_caller(workspace, team, receiver).is_ok() {
        return Ok(());
    }
    let mut state =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    state["teams"][team]["leader_receiver"] = Value::Null;
    state["teams"][team]["team_owner"] = owner.clone();
    StateRepository::new(workspace)
        .save(
            StateWriteIntent::ScopedClaimLeaderFreshCaller {
                team_key: team,
                expected_owner: &row["team_owner"],
                expected_receiver: receiver,
            },
            &state,
        )
        .map_err(|e| e.to_string())?;
    registry::unregister_rpc(workspace, team, receiver)?;
    Err(UNVERIFIED.into())
}

pub(crate) const INVALID_PI_ARGS: &str = "invalid Pi leader arguments; use one --mode rpc";

pub(crate) fn start_rpc_leader(
    workspace: &Path,
    provider: Provider,
    args: &[String],
    process: bool,
    envelope: bool,
) -> Result<(), String> {
    if args.iter().any(|arg| arg == "--")
        || provider == Provider::Pi
            && !crate::lifecycle::launch::pi_mcp::parse_pi_leader_args(args)
                .is_ok_and(|args| args.rpc)
    {
        return Err(INVALID_PI_ARGS.into());
    }
    let reservation = persist::reserve_leader_launch(workspace).map_err(|e| e.to_string())?;
    let mut plan = super::leader_start_plan_with_ambient_authority(
        provider,
        args,
        workspace,
        false,
        false,
        None,
        LeaderStartRoute {
            external_leader: false,
            in_tmux: process,
            managed_client_attach_mode: Some(ManagedClientAttachMode::PiRpc),
            managed_exec_provider: process,
            allow_nested_attach: false,
            independent: true,
        },
    )
    .map_err(|e| e.to_string())?;
    if process {
        return process::start_process_leader(plan, reservation, envelope);
    }
    let identity = plan.identity.as_ref().ok_or(UNVERIFIED)?;
    let team = identity.team_id.as_str();
    let workspace = &plan.workspace;
    let session = plan.session_name.as_ref().ok_or(UNVERIFIED)?;
    let window = plan.leader_window.as_ref().ok_or(UNVERIFIED)?;
    let transport = crate::transport_factory::tmux_workspace_transport(workspace);
    let before =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let previous = if before["teams"]
        .as_object()
        .is_some_and(|teams| !teams.is_empty())
    {
        &before["teams"][team]
    } else {
        &before
    };
    let prepared = pi_rpc::prepare(workspace, team, "leader")?;
    let marker = &prepared.marker;
    let nonce = pi_rpc::nonce()?;
    // A reused tmux server can have a different registry and Pi home.
    for key in [
        "HOME",
        "TMUX_TMPDIR",
        "TMPDIR",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
    ] {
        if let Ok(value) = std::env::var(key) {
            plan.leader_env.insert(key.into(), value);
        }
    }
    let mut argv = std::mem::take(&mut plan.provider_argv);
    prepared.wrap(&mut argv)?;
    // Dispatch the shared relay through the leader exit hook. No additional
    // process or pipe sits between the relay and Pi.
    argv.insert(1, "pi".into());
    argv.insert(3, team.into());
    let staged = transport.stage_worker(&argv, Some(&marker.generation));
    let spawned = super::ensure_managed_leader_pane(
        &transport, session, window, &plan, &staged, workspace, false,
    )
    .map_err(|_| "pi_rpc: managed pane spawn failed")?;
    let birth = spawned.child_pid.and_then(carrier::birth_identity);
    let mut publication = None;
    let startup = (|| {
        let (result, stderr) = super::lock_down_window_rename(&transport, session, &spawned.window);
        super::write_window_rename_lockdown_event(workspace, &result, &stderr);
        if birth.is_none()
            || !transport
                .set_pane_binding_nonce_if_unset(&spawned.pane_id, &nonce)
                .is_ok_and(|actual| actual == nonce)
        {
            return Err(UNVERIFIED.to_owned());
        }
        let mut metadata = json!({"pi_rpc_team":team,"nonce":nonce,"binding_nonce":nonce});
        process::mark(&mut metadata, provider, marker);
        publication = super::persist_managed_leader_binding_with_metadata(
            &plan, workspace, &spawned, metadata,
        )
        .map_err(|e| e.to_string())?;
        let grant = publication.as_ref().ok_or(UNVERIFIED)?;
        verify_publication(workspace, team, marker, grant, &spawned, &nonce)?;
        transport
            .publish_worker(&marker.generation)
            .map_err(|_| UNVERIFIED)?;
        let client = wait_ready(workspace, team, marker, &transport, &spawned, provider)?;
        verify_publication(workspace, team, marker, grant, &spawned, &nonce)?;
        Ok(client)
    })();
    let client = match startup {
        Ok(client) => client,
        Err(error) => {
            if let Ok(client) = pi_rpc::connect(workspace, team, "leader") {
                if client.marker() == marker {
                    let _ = client.drain(false);
                }
            }
            let restored = rollback(workspace, team, marker, &nonce, previous);
            let index = publication
                .as_ref()
                .map(InceptionRegistryPublication::restore)
                .transpose();
            if let Some(pane) = owned_pane(&transport, &spawned, birth.as_deref()) {
                transport
                    .kill_pane(&pane.pane_id)
                    .map_err(|_| "pi_rpc: pane rollback failed")?;
            }
            restored?;
            index.map_err(|_| "pi_rpc: registry rollback failed")?;
            return Err(error);
        }
    };
    prepared.keep();
    drop(reservation);
    // From here on, even an occupied socket or a broken stdout is only a
    // client failure. Never retry the launch or tear down the published pane.
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let hint = if provider == Provider::Pi {
            pi_rpc::attach_command(workspace, team, "leader")
        } else {
            crate::structured::attach_command(workspace, team, "leader")
        };
        eprintln!("{hint}");
        Ok(())
    } else {
        client.stream(envelope)
    }
}

fn owned_pane(
    transport: &dyn Transport,
    spawned: &SpawnResult,
    birth: Option<&str>,
) -> Option<PaneInfo> {
    let pid = spawned.child_pid?;
    let birth = birth?;
    transport.list_targets().ok()?.into_iter().find(|p| {
        p.pane_id == spawned.pane_id
            && p.session == spawned.session
            && p.pane_pid == Some(pid)
            && carrier::birth_identity(pid).as_deref() == Some(birth)
    })
}

fn verify_publication(
    workspace: &Path,
    team: &str,
    marker: &Marker,
    grant: &InceptionRegistryPublication,
    spawned: &SpawnResult,
    nonce: &str,
) -> Result<(), String> {
    let d = crate::direct_delivery::directory(workspace, Some(team))?;
    let r = &d.state["leader_receiver"];
    let entry = grant.current_entry().ok_or(UNVERIFIED)?;
    if !valid(&d.state, team, r)
        || !matches_entry(&entry, r)
        || entry.workspace != workspace
        || crate::structured::marker(r) != &json!(marker)
        || r["nonce"] != nonce
        || r["pane_id"] != spawned.pane_id.as_str()
        || carrier::pane_pid(r) != spawned.child_pid
    {
        return Err(UNVERIFIED.into());
    }
    let transport = crate::transport_factory::leader_endpoint_transport(
        r["tmux_socket"].as_str().ok_or(UNVERIFIED)?,
    );
    let pane = owned_pane(
        transport.as_ref(),
        spawned,
        r["pane_birth_identity"].as_str(),
    )
    .ok_or(UNVERIFIED)?;
    if pane
        .leader_env
        .get(PANE_BINDING_NONCE_METADATA_KEY)
        .map(String::as_str)
        != Some(nonce)
    {
        return Err(UNVERIFIED.into());
    }
    d.verify_pi_rpc(
        "leader",
        spawned.child_pid.ok_or(UNVERIFIED)?,
        Instant::now() + Duration::from_secs(5),
    )
}

fn wait_ready(
    workspace: &Path,
    team: &str,
    marker: &Marker,
    transport: &dyn Transport,
    spawned: &SpawnResult,
    provider: Provider,
) -> Result<Client, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(client) = pi_rpc::connect(workspace, team, "leader") {
            if client.marker() != marker {
                return Err(UNVERIFIED.into());
            }
            if client.ready().is_ok() {
                return Ok(client);
            }
        }
        if !marker.socket.parent().is_some_and(Path::is_dir)
            || super::leader_provider_health(
                transport,
                &spawned.pane_id,
                if provider == Provider::Pi {
                    "pi"
                } else {
                    "codex"
                },
            ) != super::LeaderProviderHealth::Alive
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("pi_rpc: leader state or scoped tools handshake not verified".into())
}

/// Only the process inside this exact pane calls the relay and owns exit
/// cleanup. In particular an attach client never executes this path.
pub(crate) fn host(workspace: &Path, team: &str, args: &[String]) -> Result<i32, String> {
    let [socket, generation, separator, program, ..] = args else {
        return Err(UNVERIFIED.into());
    };
    let d = crate::direct_delivery::directory(workspace, Some(team))?;
    let r = &d.state["leader_receiver"];
    let marker: Marker =
        serde_json::from_value(crate::structured::marker(r).clone()).map_err(|_| UNVERIFIED)?;
    let chain = crate::state::caller::ancestors();
    if separator != "--"
        || r["provider"] != program.as_str()
        || !valid(&d.state, team, r)
        || !carrier::pane_pid(r).is_some_and(|pid| chain.contains(&pid))
        || !process::registered(workspace, r)
        || marker.generation != *generation
        || marker.socket != Path::new(socket)
        || marker.socket.try_exists().map_err(|_| UNVERIFIED)?
    {
        return Err(UNVERIFIED.into());
    }
    let result = pi_rpc::run(args);
    // Serialize with a failing first launch: rollback should restore the
    // preimage rather than racing a normal host exit.
    let cleanup = persist::reserve_leader_launch(workspace)
        .map_err(|e| e.to_string())
        .and_then(|_guard| release(workspace, team, r));
    if cleanup.is_err() {
        eprintln!("pi_rpc: leader exit cleanup incomplete");
    }
    result
}

fn rollback(
    workspace: &Path,
    team: &str,
    marker: &Marker,
    nonce: &str,
    previous: &Value,
) -> Result<(), String> {
    let state =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let row = &state["teams"][team];
    let receiver = &row["leader_receiver"];
    if crate::structured::marker(receiver) != &json!(marker)
        || receiver["nonce"] != nonce
        || !valid(row, team, receiver)
    {
        return Ok(());
    }
    // A normal claim cannot lower owner_epoch. Use the exact-grant restore
    // intent so the lock-held comparison also covers the no-owner preimage.
    StateRepository::new(workspace)
        .save(
            StateWriteIntent::RestoreExactTeamOwnerAndReceiver {
                team_key: team,
                expected_owner: &row["team_owner"],
                expected_receiver: receiver,
                previous_owner: &previous["team_owner"],
                previous_receiver: &previous["leader_receiver"],
            },
            &state,
        )
        .map_err(|e| e.to_string())
}

fn release(workspace: &Path, team: &str, launched: &Value) -> Result<(), String> {
    let mut state =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let row = &mut state["teams"][team];
    let receiver = row["leader_receiver"].clone();
    let owner = row["team_owner"].clone();
    if !same_anchor(&owner, launched) || row["owner_epoch"] != launched["owner_epoch"] {
        return Ok(());
    }
    // Clean team shutdown can already have released the receiver. Never
    // create one just to record the later exit of its retained owner.
    if !receiver.is_null() {
        if !valid(row, team, &receiver) {
            return Ok(());
        }
        row["leader_receiver"]["status"] = json!("exited");
    }
    if owner.get("host").is_some() {
        row["team_owner"]["status"] = json!("exited");
    }
    for key in [
        "host",
        "host_birth",
        "host_pid",
        "codex_app_server",
        "external",
        "pane_id",
        "pane",
        "pane_pid",
        "pane_birth_identity",
        "pi_rpc",
        "binding_nonce",
        "nonce",
    ] {
        for record in ["leader_receiver", "team_owner"] {
            if let Some(fields) = row[record].as_object_mut() {
                fields.remove(key);
            }
        }
    }
    row["leader_client"] = Value::Null;
    StateRepository::new(workspace)
        .save(
            StateWriteIntent::ScopedClaimLeaderFreshCaller {
                team_key: team,
                expected_owner: &owner,
                expected_receiver: &receiver,
            },
            &state,
        )
        .map_err(|e| e.to_string())?;
    registry::unregister_rpc(workspace, team, launched)
}
