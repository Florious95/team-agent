//! Status read-model facade. RuntimeSnapshot is the sole live + persisted assembler.
use super::*;
use std::path::PathBuf;

mod snapshot;
pub(crate) use snapshot::RuntimeSnapshot;

mod format;
pub use format::format_approvals;

mod approvals;
pub use approvals::approvals_scoped;

mod agents;
use agents::*;

mod compact;

mod brief;
pub(crate) use brief::{format_status_brief, registered_agent_exists, status_brief_scoped};
#[cfg(test)]
pub(crate) use brief::{
    with_test_nodeprobe, with_test_nodeprobe_candidates, with_test_nodeprobe_resolver_delay,
    with_test_nodeprobe_unbound,
};

mod runtime;
pub(super) use runtime::*;

#[cfg(test)]
mod tests;

pub fn status_scoped(
    workspace: &Path,
    state: &Value,
    owner_team_id: Option<&str>,
    compact: bool,
    detail: bool,
) -> Result<Value, CliError> {
    let snapshot = RuntimeSnapshot::assemble(workspace, state, owner_team_id)?;
    if compact && !detail {
        Ok(snapshot.compact())
    } else {
        let mut full = snapshot.into_full();
        if full["agents"].as_object().is_some_and(|rows| {
            rows.values()
                .any(|row| row["stale_reason"] == "pi_rpc_unverified")
        }) {
            full["all_spawned"] = json!(false);
            for key in ["ready", "all_spawned", "mcp_ready"] {
                full["readiness"][key] = json!(false);
            }
            full["readiness"]["reason"] = json!("pi_rpc_unverified");
        }
        Ok(full)
    }
}
