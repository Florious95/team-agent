//! Refresh only a verified Pi caller. A shell may outlive several Pi processes.
use super::{endpoint, pane_ancestor, read_state, same_endpoint, Failure, PaneInfo, Path, Stage, Value};
use crate::direct_delivery::pi_pane::{self, BindFailure};
use crate::lifecycle::carrier;
use Failure::{Conflict, Unreadable, Unverified};

pub(super) fn leader(team: &Value) -> (&Value, bool) {
    let old = &team["leader"];
    if team.get("leader_receiver").is_none() && old["pane_id"].is_string() && pi_pane::is_pi(old) {
        (old, old["status"].is_null() || old["status"] == "attached")
    } else {
        let row = &team["leader_receiver"];
        (row, row["status"] == "attached")
    }
}

pub(super) fn matches(row: &Value, chain: &[u32]) -> Result<bool, Failure> {
    let Some(pi) = row.get("pi_occupant") else {
        // A verified old-format seat is migrated by refresh_pi before matching.
        return Ok(!pi_pane::is_pi(row) || crate::structured::managed(row));
    };
    let Some(&pid) = chain.iter().find(|&&p| pi["pid"] == p) else {
        return Ok(false);
    };
    if carrier::birth_identity(pid).ok_or(Unverified(Stage::ProcessIdentity))? != pi["birth"] {
        return Ok(false);
    }
    if std::env::var("PI_SESSION_ID")
        .ok()
        .zip(pi["session"].as_str())
        .is_some_and(|(current, bound)| current != bound)
    {
        return Err(Conflict);
    }
    Ok(true)
}

// A new MCP server can be the first caller after a toggle. Refresh only
// the pane actually containing this invocation, before capturing authority.
pub(super) fn refresh_pi(
    workspace: &Path,
    state: Value,
    terminal: Option<&(String, PaneInfo)>,
    chain: &[u32],
) -> Result<Value, Failure> {
    let Some((socket, pane)) = terminal else {
        return Ok(state);
    };
    let mut needs_reread = false;
    let teams = state["teams"].as_object().filter(|t| !t.is_empty());
    let legacy = teams
        .is_none()
        .then(|| crate::state::projection::team_state_key(&state));
    for (key, team) in teams
        .into_iter()
        .flatten()
        .chain(legacy.as_ref().map(|k| (k, &state)))
    {
        if team["status"] == "shutdown" {
            continue;
        }
        let workers = team["agents"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, row)| (id.as_str(), row));
        let (receiver, attached) = leader(team);
        for (id, row) in workers.chain([("leader", receiver)]) {
            if !pi_pane::is_pi(row)
                || (id == "leader" && !attached)
                || (id != "leader" && row["status"] != "running")
                || crate::structured::managed(row)
                || row["pane_id"] != pane.pane_id.as_str()
                || !endpoint(team, row).is_some_and(|bound| same_endpoint(&bound, socket))
            {
                continue;
            }
            let d =
                crate::direct_delivery::directory(workspace, Some(key)).map_err(|_| Unreadable)?;
            let e = d.endpoint(id).map_err(|_| Conflict)?;
            if e.pane_id != pane.pane_id.as_str() || !same_endpoint(&e.socket, socket) {
                return Err(Conflict);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let pi = match pi_pane::observe(&e, deadline) {
                Ok(pi) => pi,
                Err(err) if err == pi_pane::EMPTY => continue,
                Err(_) => return Err(Unverified(Stage::ForegroundPi)),
            };
            // Pi can rebind across a root change. Ignore a stale pane address
            // only after a refusal, never after a failed commit.
            match pi.try_bind(&d, &e, Some(chain)) {
                // A concurrent delivery may already have bound this Pi.
                Ok(_) => needs_reread = true,
                Err(BindFailure::Check(err)) if err == pi_pane::CLAIM => {
                    if pane_ancestor(row, chain)?.is_some() {
                        return Err(Conflict);
                    }
                }
                Err(BindFailure::Check(_)) => return Err(Unverified(Stage::ForegroundPi)),
                Err(BindFailure::Commit(_)) => return Err(Unverified(Stage::SeatRecord)),
            }
        }
    }
    if needs_reread {
        read_state(workspace)
    } else {
        Ok(state)
    }
}
