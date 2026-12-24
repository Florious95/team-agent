//! A worker leading a child team lends its channel, not its seat authority.
//! The child owns the lease and inbox; only the parent owns the relay.
use super::{identity::Target, managed, Result, INVALID, TIMEOUT};
use crate::{
    direct_delivery::{directory, Directory},
    leader::start::rpc,
    provider::Provider,
    state::{caller, ownership},
    topology,
    transport::PaneInfo,
};
use serde_json::{json, Value};
use std::{path::Path, time::Instant};

pub(crate) fn worker_on_endpoint<'a>(
    state: &'a Value,
    endpoint: &str,
    pane: &PaneInfo,
) -> Option<(&'a str, String)> {
    state["teams"].as_object()?.iter().find_map(|(team, row)| {
        let id = topology::active_worker_on_endpoint(row, endpoint, pane)?;
        managed(&row["agents"][&id]).then_some((team.as_str(), id))
    })
}

/// A restarted worker can inherit only its own child's logical quick-start
/// session. The old anchor must agree internally; bind() independently proves
/// the caller, native process and new relay generation before publication.
pub(crate) fn reclaim_session(
    workspace: &Path,
    state: &Value,
    team: &str,
    parent: &str,
    agent: &str,
) -> Option<crate::model::ids::LeaderSessionUuid> {
    let child = &state["teams"][team];
    let r = &child["leader_receiver"];
    let parent_row = &state["teams"][parent];
    let worker = &parent_row["agents"][agent];
    let identity = crate::leader::leader_identity_context(workspace, Some(team), None).ok()?;
    for path in [
        &child["workspace"],
        &parent_row["workspace"],
        &r["authorized_team_workspace"],
    ] {
        if Path::new(path.as_str()?).canonicalize().ok()? != identity.workspace_abspath {
            return None;
        }
    }
    (parent != team
        && child["parent_team_key"] == parent
        && r["nested_worker"]["team"] == parent
        && r["nested_worker"]["agent"] == agent
        && r["leader_session_uuid"] == identity.leader_session_uuid.as_str()
        && super::route(r) == super::route(worker)
        && rpc::valid(child, team, r))
    .then_some(identity.leader_session_uuid)
}

/// Upgrade the canonical tmux observation before publishing the lease CAS.
/// A pane match is a fence, never permission to inherit a channel.
pub(crate) fn bind(
    workspace: &Path,
    state: &mut Value,
    team: &str,
    observed: &PaneInfo,
) -> Result<()> {
    let row = &state["teams"][team];
    let r = &row["leader_receiver"];
    let Some((parent, agent)) = r["tmux_socket"]
        .as_str()
        .and_then(|socket| worker_on_endpoint(state, socket, observed))
    else {
        return if row["team_owner"].get("nested_worker").is_some() {
            Err(INVALID.into())
        } else {
            Ok(())
        };
    };
    let member = caller::resolve(workspace)?.member.ok_or(INVALID)?;
    if member.team != parent || member.agent != agent || team == parent {
        return Err(INVALID.into());
    }
    let worker = directory(workspace, Some(parent))?;
    let target = Target::resolve(&worker, &agent)?;
    let proof = super::identity::Proof::read(&target.scope.marker)?;
    if !caller::ancestors().contains(&proof.pi) {
        return Err(INVALID.into());
    }
    target.verify(proof.relay, Instant::now() + TIMEOUT)?;
    let mut receiver = r.clone();
    receiver["mode"] = json!("structured");
    receiver["transport_kind"] = json!("structured");
    let provider = if target.protocol.single() {
        return Err(INVALID.into());
    } else if target.protocol == super::host::Protocol::Methods {
        Provider::Codex
    } else {
        Provider::Pi
    };
    receiver["provider"] = json!(provider);
    receiver["nested_worker"] = json!({"team":parent, "agent":agent});
    receiver["pi_rpc_team"] = json!(team);
    receiver["nonce"] = r["binding_nonce"].clone();
    rpc::process::mark(&mut receiver, provider, &target.scope.marker);
    let mut owner = row["team_owner"].clone();
    if owner.get("nested_worker").is_some() && !rpc::same_anchor(&owner, &receiver) {
        return Err(INVALID.into());
    }
    rpc::anchor_owner(&mut owner, &receiver);
    let grant = ownership::OwnershipWrite::new()
        .with_team_owner(owner)
        .with_leader_receiver(receiver);
    ownership::write_owner(state, team, grant);
    verify(&state["teams"][team], team, &target)
}

fn verify(row: &Value, team: &str, target: &Target) -> Result<()> {
    let r = &row["leader_receiver"];
    let s = &target.scope;
    if !rpc::valid(row, team, r)
        || s.team == team
        || s.agent == "leader"
        || row["parent_team_key"].as_str().is_some_and(|p| p != s.team)
        || r["nested_worker"]["team"] != s.team
        || r["nested_worker"]["agent"] != s.agent
        || r["provider"] != target.protocol.provider()
        || *super::marker(r) != json!(s.marker)
        || !target.matches_pane(r)
    {
        return Err(INVALID.into());
    }
    let socket = r["tmux_socket"].as_str().ok_or(INVALID)?;
    let transport =
        crate::transport_factory::bounded_endpoint_transport(socket, Instant::now() + TIMEOUT);
    let targets = transport.list_targets().map_err(|_| INVALID)?;
    if !targets.iter().any(|pane| {
        topology::live_leader_anchor(r, socket, pane)
            && pane
                .leader_env
                .get(crate::tmux_backend::PANE_BINDING_NONCE_METADATA_KEY)
                .map(String::as_str)
                == r["nonce"].as_str()
            && topology::active_worker_on_endpoint(row, socket, pane).is_none()
    }) {
        return Err(INVALID.into());
    }
    Ok(())
}

pub(super) fn resolve(child: &Directory) -> Result<Target> {
    let seat = &child.state["leader_receiver"]["nested_worker"];
    let team = seat["team"].as_str().ok_or(INVALID)?;
    let agent = seat["agent"]
        .as_str()
        .filter(|id| *id != "leader")
        .ok_or(INVALID)?;
    let worker = directory(&child.workspace, Some(team))?;
    let target = Target::resolve(&worker, agent)?;
    verify(&child.state, child.team.as_deref().ok_or(INVALID)?, &target)?;
    Ok(target)
}

/// Only a canonical, currently bound child can name the inbox for this relay.
pub(super) fn inbox(target: &Target, team: &str) -> Result<Directory> {
    let child = directory(&target.scope.workspace, Some(team))?;
    if child.team.as_deref() != Some(team) {
        return Err(INVALID.into());
    }
    verify(&child.state, team, target)?;
    Ok(child)
}
