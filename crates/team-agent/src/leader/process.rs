//! Non-terminal leader leases. A relay is a lifetime anchor, never a caller.
use super::{
    carrier, persist, pi_rpc, registry, Marker, Provider, StateRepository, StateWriteIntent,
    UNVERIFIED,
};
use crate::structured;
use serde_json::{json, Value};
use std::{
    io::{IsTerminal, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) fn mark(receiver: &mut Value, provider: Provider, marker: &Marker) {
    if provider == Provider::Pi {
        receiver["pi_rpc"] = json!(marker);
        receiver["pi_rpc_mode"] = json!(true);
    } else {
        receiver["codex_app_server"] = json!(marker);
    }
}

pub(crate) fn pid(row: &Value) -> Option<u32> {
    u32::try_from(row["host_pid"].as_u64()?)
        .ok()
        .filter(|n| *n > 1)
}

pub(crate) fn alive(row: &Value) -> Option<bool> {
    let pid = pid(row)?;
    let expected = row["host_birth"].as_str()?;
    if let Some(birth) = carrier::birth_identity(pid) {
        return Some(birth == expected);
    }
    if unsafe { libc::kill(pid as _, 0) } < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return Some(false);
    }
    None
}

pub(crate) fn same(left: &Value, right: &Value) -> bool {
    [
        "host",
        "host_pid",
        "host_birth",
        "provider",
        "pi_rpc_team",
        "workspace",
        "leader_session_uuid",
        "owner_epoch",
        "nonce",
        "transport_kind",
    ]
    .iter()
    .all(|&key| !left[key].is_null() && left[key] == right[key])
        && ["pi_rpc", "pi_rpc_mode", "codex_app_server", "external"]
            .iter()
            .all(|&k| left[k] == right[k])
}

pub(crate) fn valid(row: &Value, team: &str, r: &Value) -> bool {
    same(&row["team_owner"], r)
        && r["pi_rpc_team"] == team
        && r["status"] == "attached"
        && r["owner_epoch"] == row["owner_epoch"]
        && r["owner_epoch"].as_u64().is_some_and(|v| v > 0)
        && r["mode"] == r["transport_kind"]
        && r["pane_id"].is_null()
        && r["tmux_socket"].is_null()
        && match r["host"].as_str() {
            Some("process") => structured::marker(r).is_object() && r["mode"] == "structured",
            Some("external") => r["external"].is_object() && r["mode"] == "external_conversation",
            _ => false,
        }
}

pub(crate) fn registered(workspace: &Path, r: &Value) -> bool {
    registry::snapshots()
        .iter()
        .any(|entry| entry.workspace == workspace && super::matches_entry(entry, r))
}

pub(crate) fn live(workspace: &Path, r: &Value) -> bool {
    let Some(team) = r["pi_rpc_team"].as_str() else {
        return false;
    };
    if r["workspace"] != json!(workspace) || alive(r) != Some(true) || !registered(workspace, r) {
        return false;
    }
    let Ok(d) = crate::direct_delivery::directory(workspace, Some(team)) else {
        return false;
    };
    if d.state["leader_receiver"] != *r || !valid(&d.state, team, r) {
        return false;
    }
    if r["host"] == "external" {
        super::external::probe(r).is_ok()
    } else {
        // The host must be registered before the provider can start. A
        // responsive probe alone can precede the scoped tools handshake.
        pi_rpc::Client::resolve(&d, "leader")
            .and_then(|client| client.ready())
            .is_ok_and(|s| s.cwd == workspace)
    }
}

pub(crate) fn native(r: &Value, chain: &[u32]) -> bool {
    if r["host"] == "external" {
        return super::external::caller(r, chain);
    }
    let Ok(marker) = serde_json::from_value::<Marker>(structured::marker(r).clone()) else {
        return false;
    };
    let Ok(proof) = structured::identity::Proof::read(&marker) else {
        return false;
    };
    chain.contains(&proof.pi)
        && chain.contains(&proof.relay)
        && (r["host"] != "process" || pid(r) == Some(proof.relay) && alive(r) == Some(true))
}

pub(super) fn previous<'a>(state: &'a Value, team: &str) -> &'a Value {
    if state["teams"].as_object().is_some_and(|t| !t.is_empty()) {
        &state["teams"][team]
    } else {
        state
    }
}

pub(super) fn publish(
    workspace: &Path,
    team: &str,
    before: &Value,
    mut r: Value,
) -> Result<Value, String> {
    let old = previous(before, team);
    let mut state = before.clone();
    if !state.is_object() {
        state = json!({})
    }
    let epoch = old["owner_epoch"]
        .as_u64()
        .unwrap_or(0)
        .max(old["team_owner"]["owner_epoch"].as_u64().unwrap_or(0))
        .checked_add(1)
        .ok_or(UNVERIFIED)?;
    r["owner_epoch"] = json!(epoch);
    r["workspace"] = json!(workspace);
    r["pi_rpc_team"] = json!(team);
    r["nonce"] = json!(pi_rpc::nonce()?);
    r["status"] = json!("attached");
    r["provider_attribution"] = json!("attributed");
    r["transport_kind"] = r["mode"].clone();
    let mut owner = r.clone();
    owner["claimed_at"] = json!(chrono::Utc::now().to_rfc3339());
    let row = &mut state["teams"][team];
    row["team_key"] = json!(team);
    row["workspace"] = json!(workspace);
    row["leader_client"] = Value::Null;
    row["leader_receiver"] = r.clone();
    row["team_owner"] = owner.clone();
    row["owner_epoch"] = json!(epoch);
    if !row["agents"].is_object() {
        row["agents"] = json!({})
    }
    if !state["active_team_key"].is_string() {
        state["active_team_key"] = json!(team)
    }
    StateRepository::new(workspace)
        .save(
            StateWriteIntent::ScopedClaimLeaderFreshCaller {
                team_key: team,
                expected_owner: &old["team_owner"],
                expected_receiver: &old["leader_receiver"],
            },
            &state,
        )
        .map_err(|e| e.to_string())?;
    let index =
        registry::register_binding_from_state_best_effort(workspace, Some(team), "structured");
    let failure = if index.is_none_or(|i| i.status != "registered") {
        Some("leader registry write failed")
    } else if !registered(workspace, &r) {
        Some("leader registry readback mismatch")
    } else if !crate::direct_delivery::directory(workspace, Some(team))
        .is_ok_and(|d| valid(&d.state, team, &r) && d.state["leader_receiver"] == r)
    {
        Some("owner/receiver publication mismatch")
    } else {
        None
    };
    if let Some(error) = failure {
        restore(workspace, team, old, &r)?;
        return Err(error.into());
    }
    Ok(r)
}

pub(super) fn restore(
    workspace: &Path,
    team: &str,
    previous: &Value,
    r: &Value,
) -> Result<(), String> {
    let state =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let row = &state["teams"][team];
    if row["leader_receiver"] != *r || !same(&row["team_owner"], r) {
        return Ok(());
    }
    StateRepository::new(workspace)
        .save(
            StateWriteIntent::RestoreExactTeamOwnerAndReceiver {
                team_key: team,
                expected_owner: &row["team_owner"],
                expected_receiver: r,
                previous_owner: &previous["team_owner"],
                previous_receiver: &previous["leader_receiver"],
            },
            &state,
        )
        .map_err(|e| e.to_string())?;
    registry::unregister_rpc(workspace, team, r)?;
    if previous["leader_receiver"]["status"] == "attached" {
        registry::register_binding_from_state_best_effort(workspace, Some(team), "restore");
    }
    Ok(())
}

/// Restart may restore a released receiver, never replace or mint its owner.
pub(crate) fn renew(workspace: &Path, team: &str) -> Result<(), String> {
    let mut state =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let previous = state["teams"][team].clone();
    let owner = &previous["team_owner"];
    if owner["pi_rpc_team"] != team
        || owner["workspace"] != json!(workspace)
        || owner["owner_epoch"] != previous["owner_epoch"]
        || !native(owner, &crate::state::caller::ancestors())
    {
        return Err(UNVERIFIED.into());
    }
    if !previous["leader_receiver"].is_null() {
        return super::verify_caller(workspace, team, &previous["leader_receiver"]);
    }
    let mut r = owner.clone();
    r.as_object_mut().ok_or(UNVERIFIED)?.remove("claimed_at");
    if !valid(&previous, team, &r) {
        return Err(UNVERIFIED.into());
    }
    state["teams"][team]["leader_receiver"] = r.clone();
    StateRepository::new(workspace)
        .save(
            StateWriteIntent::ScopedClaimLeaderFreshCaller {
                team_key: team,
                expected_owner: owner,
                expected_receiver: &Value::Null,
            },
            &state,
        )
        .map_err(|e| e.to_string())?;
    registry::register_binding_from_state_best_effort(workspace, Some(team), "restart");
    if let Err(e) = super::verify_caller(workspace, team, &r) {
        restore(workspace, team, &previous, &r)?;
        return Err(e);
    }
    Ok(())
}

pub(super) fn start_process_leader<G>(
    mut plan: super::super::LeaderStartPlan,
    reservation: G,
    envelope: bool,
) -> Result<(), String> {
    let identity = plan.identity.as_ref().ok_or(UNVERIFIED)?;
    let team = identity.team_id.as_str();
    let workspace = &plan.workspace;
    let before =
        persist::load_runtime_state_without_migrations(workspace).map_err(|e| e.to_string())?;
    let old = previous(&before, team);
    if super::super::super::lease::observed_bound_leader_live(old).map_err(|e| e.to_string())?
        != Some(false)
    {
        return Err("leader occupied".into());
    }
    let prepared = pi_rpc::prepare(workspace, team, "leader")?;
    let marker = &prepared.marker;
    let mut argv = std::mem::take(&mut plan.provider_argv);
    prepared.wrap(&mut argv)?;
    let mut cmd = Command::new(&argv[0]);
    cmd.arg("__structured-leader")
        .arg(team)
        .args(&argv[2..])
        .envs(plan.leader_env)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in [
        "TMUX",
        "TMUX_PANE",
        "PI_SESSION_FILE",
        "PI_SESSION_ID",
        "PI_MODEL",
        "TEAM_AGENT_OWNER_TEAM_ID",
        "TEAM_AGENT_LEADER_SESSION_UUID",
        "TEAM_AGENT_TEAM_ID",
    ] {
        cmd.env_remove(key);
    }
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut gate = child.stdin.take().ok_or(UNVERIFIED)?;
    let mut published = None;
    let result = (|| {
        let pid = child.id();
        let birth = carrier::birth_identity(pid).ok_or(UNVERIFIED)?;
        let mut r = json!({"host":"process","mode":"structured","host_pid":pid,"host_birth":birth,"provider":argv[5],
            "leader_session_uuid":identity.leader_session_uuid});
        mark(&mut r, plan.provider, marker);
        published = Some(publish(workspace, team, &before, r)?);
        gate.write_all(marker.generation.as_bytes())
            .map_err(|_| UNVERIFIED)?;
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(18);
        while Instant::now() < deadline && child.try_wait().map_err(|_| UNVERIFIED)?.is_none() {
            if let Ok(client) = pi_rpc::connect(workspace, team, "leader") {
                if client.marker() != marker {
                    return Err(UNVERIFIED.to_owned());
                }
                if client.ready().is_ok_and(|s| s.cwd == *workspace)
                    && registered(workspace, published.as_ref().ok_or(UNVERIFIED)?)
                {
                    return Ok(client);
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        Err("structured: session or scoped tools handshake not verified".into())
    })();
    let client = match result {
        Ok(client) => client,
        Err(e) => {
            if let Some(r) = published {
                if let Ok(c) = pi_rpc::connect(workspace, team, "leader") {
                    if c.marker() == marker {
                        let _ = c.drain(true);
                    }
                }
                restore(workspace, team, old, &r)?;
            }
            drop(reservation);
            let until = Instant::now() + Duration::from_secs(7);
            while Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(40))
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(e);
        }
    };
    prepared.keep();
    drop(reservation);
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        eprintln!("{}", structured::attach_command(workspace, team, "leader"));
        Ok(())
    } else {
        client.stream(envelope)
    }
}

pub(crate) fn host(workspace: &Path, args: &[String]) -> Result<i32, String> {
    let [team, socket, generation, separator, provider, ..] = args else {
        return Err(UNVERIFIED.into());
    };
    let mut permit = [0; 32];
    std::io::stdin()
        .read_exact(&mut permit)
        .map_err(|_| UNVERIFIED)?;
    let d = crate::direct_delivery::directory(workspace, Some(team))?;
    let r = &d.state["leader_receiver"];
    let marker = structured::marker(r);
    if generation.as_bytes() != permit
        || separator != "--"
        || r["provider"] != provider.as_str()
        || r["host"] != "process"
        || marker["generation"] != generation.as_str()
        || marker["socket"] != socket.as_str()
        || pid(r) != Some(std::process::id())
        || alive(r) != Some(true)
        || !valid(&d.state, team, r)
        || !registered(workspace, r)
    {
        return Err(UNVERIFIED.into());
    }
    let result = pi_rpc::run(&args[1..]);
    let _guard = persist::reserve_leader_launch(workspace).map_err(|e| e.to_string())?;
    super::release(workspace, team, r)?;
    result
}
