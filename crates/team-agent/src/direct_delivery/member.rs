//! A CLI member's home team is a default, not a limit on addressing.
use super::{cli_directory, AddressError, Directory};
use serde_json::json;
use std::path::Path;

/// Select exactly as for an operator. Leadership affects only this address's signature.
pub(crate) fn member_directory(
    home: &Path,
    member_team: &str,
    workspace: &Path,
    team: Option<&str>,
    recipient: &str,
) -> Result<(Directory, bool, bool), AddressError> {
    let workspace = crate::model::paths::canonical_run_workspace(workspace)
        .map_err(|e| AddressError::new("internal_runtime_error", e.to_string()))?;
    let local = workspace == home || workspace.canonicalize().ok().zip(home.canonicalize().ok())
        .is_some_and(|(a, b)| a == b);
    let (directory, offline) = cli_directory(&workspace, team.or(local.then_some(member_team)), recipient)?;
    let leads = directory.team.as_deref().is_some_and(|key| {
        (!local || key != member_team) && leads_selected_team(&directory, key)
    });
    Ok((directory, leads, offline))
}

fn leads_selected_team(directory: &Directory, key: &str) -> bool {
    // Verify just the lease from the selected snapshot, not its roster or launch client.
    let row = &directory.state;
    let mut lease = json!({
        "workspace": row["workspace"], "status": row["status"], "owner_epoch": row["owner_epoch"],
        "tmux_socket": row["tmux_socket"], "tmux_endpoint": row["tmux_endpoint"],
        "team_owner": row["team_owner"], "leader_receiver": row["leader_receiver"],
    });
    if let Some(receiver) = lease["leader_receiver"].as_object_mut() {
        // Older records may carry lifetime evidence on just one side.
        for field in ["pane_birth_identity", "binding_nonce", "pi_occupant"] {
            if let Some(value) = row["team_owner"].get(field) {
                if receiver.entry(field).or_insert_with(|| value.clone()) != value {
                    return false;
                }
            }
        }
    } else if row["status"] == "stopped" && row["leader_receiver"].is_null() {
        lease["status"] = json!("shutdown");
    }
    crate::state::caller::leads_for_send(&directory.workspace, key, lease)
}
