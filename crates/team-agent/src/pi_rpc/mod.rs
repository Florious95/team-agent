//! Per-generation Pi JSONL relay. The tmux pane is a lifetime and identity
//! anchor only; it never carries protocol bytes.
mod client;
mod identity;
mod lifecycle;
mod protocol;
mod queue;
mod relay;

pub use client::{attach, connect, probe, Client};
pub(crate) use client::{inject, provenance};
pub(crate) use identity::nonce;
pub use identity::{prepare, Marker, Prepared};
pub use protocol::Probe;
pub use relay::run;
use serde_json::Value;
use std::path::Path;

pub(crate) type Result<T> = std::result::Result<T, String>;
const INVALID: &str = "pi_rpc: generation or identity not verified";
const FAILED: &str = "pi_rpc: channel unavailable";
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A malformed or missing marker must never downgrade a declared RPC seat.
pub fn selected(row: &Value) -> bool {
    row.get("pi_rpc").is_some()
        || row["pi_rpc_mode"] == true
        || row.get("cli_args").is_some()
            && crate::pi_args::from_row(row)
                .and_then(|args| crate::pi_args::validate(&args))
                .unwrap_or(true)
}

pub(crate) fn row<'a>(state: &'a Value, agent: &str) -> &'a Value {
    if agent == "leader" {
        &state["leader_receiver"]
    } else {
        &state["agents"][agent]
    }
}

pub fn attach_command(workspace: &Path, team: &str, agent: &str) -> String {
    use crate::cli::shell_quote;
    format!(
        "team-agent pi-rpc attach {} --team {} --workspace {}",
        shell_quote(agent),
        shell_quote(team),
        shell_quote(&workspace.to_string_lossy())
    )
}

pub fn command(args: &[String]) -> Result<()> {
    let [op, agent, rest @ ..] = args else {
        return Err("expected pi-rpc attach AGENT --team TEAM".into());
    };
    if op != "attach" || agent.starts_with('-') || rest.len() % 2 != 0 {
        return Err("invalid pi-rpc attach arguments".into());
    }
    let mut workspace = None;
    let mut team = None;
    for pair in rest.as_chunks::<2>().0 {
        match pair[0].as_str() {
            "--team" if team.is_none() => team = Some(pair[1].as_str()),
            "--workspace" if workspace.is_none() => {
                workspace = Some(std::path::PathBuf::from(&pair[1]))
            }
            _ => return Err("invalid pi-rpc attach arguments".into()),
        }
    }
    let workspace = workspace.unwrap_or(std::env::current_dir().map_err(|_| INVALID)?);
    attach(
        &workspace,
        team.ok_or("pi-rpc attach requires --team")?,
        agent,
    )
}
