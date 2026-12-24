//! Generation-scoped JSONL channels. Host proof is separate from native protocol.
mod client;
pub(crate) mod host;
pub(crate) mod identity;
mod lifecycle;
pub(crate) mod nested;
pub(crate) mod protocol;
pub(crate) mod queue;
pub(crate) mod relay;
mod single;

pub use client::{attach, connect, probe, Client};
pub(crate) use client::{inject, provenance};
pub(crate) use identity::nonce;
pub use identity::{prepare, Marker, Prepared};
pub use protocol::Probe;
pub use relay::run;
use serde_json::Value;
use team_agent_contract::providers::owned_relay_worker;

pub(crate) type Result<T> = std::result::Result<T, String>;
pub(crate) const INVALID: &str = "pi_rpc: generation or identity not verified";
pub(crate) const FAILED: &str = "pi_rpc: channel unavailable";
pub(crate) const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Only expose a bounded diagnostic, never a raw native frame or configuration.
pub(crate) fn failure_reason(reason: &str) -> String {
    if reason.trim().is_empty() || reason.len() > 4096 {
        return "structured channel failed".into();
    }
    crate::redaction::redact_external_text(reason)
        .chars()
        .take(512)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(crate) fn row<'a>(state: &'a Value, agent: &str) -> &'a Value {
    if agent == "leader" {
        &state["leader_receiver"]
    } else {
        &state["agents"][agent]
    }
}

fn registered(row: &Value) -> Option<&'static str> {
    [&row["contract_provider"], &row["provider"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(team_agent_contract::providers::structured_leaf)
        .map(|leaf| leaf.descriptor.identity.id)
}

pub(crate) fn route(row: &Value) -> &'static str {
    if let Some(id) = registered(row) {
        return id;
    }
    match (row["provider"].as_str(), row["host"].as_str()) {
        (Some("codex"), Some("external")) => "codex_queue",
        (Some("codex" | "codex_app_server"), _) => "codex_app_server",
        (_, Some("external")) => "pi_bridge",
        _ => "pi_rpc",
    }
}

// The v1 transport retains M36's Pi diagnostics internally; report the
// actual delivery route at the CLI and inbox boundaries.
pub(crate) fn route_error(route: &str, error: String) -> String {
    if route == "pi_rpc"
        || error
            .strip_prefix(route)
            .is_some_and(|s| s.starts_with(':'))
    {
        return error;
    }
    let detail = error
        .strip_prefix("pi_rpc: ")
        .or_else(|| error.strip_prefix("structured: "))
        .unwrap_or(&error);
    format!("{route}: {detail}")
}

pub(crate) fn marker(row: &Value) -> &Value {
    if let Some(id) = registered(row) {
        &row[id]
    } else if row["provider"] == "codex"
        || row["contract_provider"]
            .as_str()
            .is_some_and(owned_relay_worker)
    {
        &row["codex_app_server"]
    } else {
        &row["pi_rpc"]
    }
}

pub(crate) fn attach_command(workspace: &std::path::Path, team: &str, agent: &str) -> String {
    use crate::cli::shell_quote;
    format!(
        "team-agent structured attach {} --team {} --workspace {}",
        shell_quote(agent),
        shell_quote(team),
        shell_quote(&workspace.to_string_lossy())
    )
}
pub(crate) fn command(cwd: &std::path::Path, args: &[String]) -> Result<()> {
    if args == ["pi-extension"] {
        print!("{}", include_str!("../lifecycle/launch/pi-inbound.ts"));
        return Ok(());
    }
    let [op, agent, rest @ ..] = args else {
        return Err("expected structured attach AGENT --team TEAM".into());
    };
    if op != "attach" || agent.starts_with('-') {
        return Err(INVALID.into());
    }
    let mut workspace = None;
    let mut team = None;
    let mut envelope = false;
    let mut iter = rest.iter();
    while let Some(key) = iter.next() {
        match key.as_str() {
            "--team" if team.is_none() => team = Some(iter.next().ok_or(INVALID)?),
            "--workspace" if workspace.is_none() => {
                workspace = Some(std::path::Path::new(iter.next().ok_or(INVALID)?))
            }
            "--jsonl-envelope" if !envelope => envelope = true,
            _ => return Err(INVALID.into()),
        }
    }
    client::attach_stream(
        workspace.unwrap_or(cwd),
        team.ok_or(INVALID)?,
        agent,
        envelope,
        false,
    )
}

pub(crate) fn managed(row: &Value) -> bool {
    row["provider"].as_str().is_some_and(owned_relay_worker)
        || row["contract_provider"]
            .as_str()
            .is_some_and(owned_relay_worker)
        || row.get("codex_app_server").is_some()
        || row.get("host").is_some()
        || row.get("nested_worker").is_some()
        || crate::pi_rpc::selected(row)
}

pub(crate) fn envelope(provider: &str, generation: &str, seq: u64, payload: &Value) -> Value {
    let kind = native_kind(payload);
    serde_json::json!({"v":1,"provider":provider,"generation":generation,"seq":seq,"kind":kind,"payload":payload})
}

pub(crate) fn native_kind(payload: &Value) -> &'static str {
    let name = payload["method"]
        .as_str()
        .or_else(|| payload["type"].as_str())
        .unwrap_or_default();
    match name {
        "error" | "turn/error" => "error",
        _ if payload.get("error").is_some() || payload["success"] == false => "error",
        "" if payload.get("id").is_some() && payload.get("result").is_some() => "response",
        "response" => "response",
        "extension_ui_request" => "request",
        _ if payload.get("method").is_some() && payload.get("id").is_some() => "request",
        "agent_end" | "turn_end" | "turn/completed" => "turn_complete",
        "message_update" => "delta",
        _ if name.ends_with("/delta") => "delta",
        _ if name.starts_with("tool_") || name.starts_with("item/") => "tool",
        _ => "activity",
    }
}
