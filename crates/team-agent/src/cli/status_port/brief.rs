//! Read-only status: native runtime samples plus accepted launch model/effort.
//!
//! This intentionally does not reuse RuntimeSnapshot: the legacy snapshot reads
//! coordinator/db/history and carries diagnostic fields that are outside the
//! status brief contract.

use crate::platform::process_table::ProcessTable;
use crate::provider::wire::{is_claude_family, parse_provider};
use serde_json::{json, Map, Value};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

mod claude_activity;
mod output;
mod projection;
mod registration;
mod sampling;

pub(crate) use output::{format_status_brief, status_brief_scoped};
use projection::{pi_session_activity, project_node_with_attach};
pub(crate) use registration::registered_agent_exists;
use registration::{registered_nodes, registered_scope};
use sampling::probe_registered_endpoints;
#[cfg(unix)]
use sampling::{native_pane_fields, run_native_tmux_list_panes};

#[cfg(test)]
use output::{format_brief_node, format_multi_node_brief};
#[cfg(test)]
use sampling::{
    parse_process_snapshots, process_snapshot_command, sample_native_panes, ProcessSnapshot,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegisteredNode {
    name: String,
    provider: String,
    model: Option<String>,
    effort: Option<String>,
    endpoint: Option<String>,
    session: Option<String>,
    window: Option<String>,
    pane: Option<String>,
    lifecycle: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbeNode {
    socket: String,
    session: String,
    window: String,
    pane: String,
    provider: String,
    activity: String,
    health: String,
    session_name: Option<String>,
    evidence_method: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BriefNode {
    name: String,
    provider: String,
    model: Option<String>,
    effort: Option<String>,
    runtime_status: String,
    activity: String,
    health: String,
    session_name: Option<String>,
    tmux_command: Option<String>,
    observation_reason: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AttachContext {
    endpoint: String,
    session: String,
    window: String,
    pane: String,
}

#[derive(Debug, Default)]
struct ProbeResult {
    nodes: Vec<ProbeNode>,
    exited: BTreeSet<(String, String, String)>,
    pane_pids: BTreeMap<(String, String, String), u32>,
    claude_processes: OnceCell<ProcessTable>,
}

impl BriefNode {
    fn unknown(node: &RegisteredNode) -> Self {
        Self {
            name: node.name.clone(),
            provider: node.provider.clone(),
            model: node.model.clone(),
            effort: node.effort.clone(),
            runtime_status: "unknown".to_string(),
            activity: "unknown".to_string(),
            health: "unknown".to_string(),
            session_name: None,
            tmux_command: None,
            observation_reason: Some("observation_inconclusive"),
        }
    }

    fn with_reason(mut self, reason: &'static str) -> Self {
        self.observation_reason = Some(reason);
        self
    }

    fn into_json(self) -> Value {
        let mut object = Map::new();
        object.insert("name".to_string(), json!(self.name));
        object.insert("provider".to_string(), json!(self.provider));
        object.insert("model".to_string(), json!(self.model));
        object.insert("effort".to_string(), json!(self.effort));
        object.insert("runtime_status".to_string(), json!(self.runtime_status));
        object.insert("activity".to_string(), json!(self.activity));
        object.insert("health".to_string(), json!(self.health));
        object.insert(
            "session_name".to_string(),
            self.session_name.map(Value::String).unwrap_or(Value::Null),
        );
        object.insert(
            "tmux_command".to_string(),
            self.tmux_command.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(reason) = self.observation_reason {
            object.insert("observation_reason".into(), json!(reason));
        }
        Value::Object(object)
    }
}

fn project_status_nodes(
    _workspace: &Path,
    state: &Value,
    agent: Option<&str>,
    mut contract_seats: Option<&mut Map<String, Value>>,
) -> Vec<(BriefNode, Option<AttachContext>)> {
    #[cfg(not(unix))]
    let _ = &mut contract_seats;
    let registered = registered_nodes(state, agent);
    #[cfg(unix)]
    let is_native = |node: &RegisteredNode| registered_scope(state).get("agents")
        .and_then(|agents| agents.get(&node.name)).is_some_and(crate::contract_runtime::framework::is_contract);
    let legacy: Vec<_> = registered
        .iter()
        .filter(|_node| {
            #[cfg(unix)]
            if is_native(_node) {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    let probes = probe_registered_endpoints(&legacy);
    #[cfg(unix)]
    let mut native_panes = BTreeMap::<String, Option<BTreeSet<String>>>::new();
    registered
        .iter()
        .map(|node| {
            #[cfg(unix)]
            if is_native(node) {
                let mut brief = BriefNode::unknown(node).with_reason("native_runtime_projection_unavailable");
                let native = crate::contract_runtime::framework::project_seat_with_row(
                    _workspace,
                    &crate::state::projection::team_state_key(state),
                    &node.name,
                    registered_scope(state).get("agents").and_then(|agents| agents.get(&node.name)),
                );
                let pane_missing = native.as_ref().ok().filter(|row| row["status"] != "stopped").and_then(|row|
                    row["native_endpoint"].as_str().zip(row["native_pane"].as_str())
                ).is_some_and(|(endpoint, pane)| {
                    !endpoint.is_empty() && !pane.is_empty() && native_panes.entry(endpoint.to_owned()).or_insert_with(|| {
                        run_native_tmux_list_panes(endpoint)?.lines()
                            .map(|line| native_pane_fields(line).map(|fields| fields[2].to_owned())).collect()
                    }).as_ref().is_some_and(|panes| !panes.contains(pane))
                });
                if let Some(seats) = contract_seats.as_deref_mut() {
                    let fields = native.as_ref().ok().filter(|row| !pane_missing && row["bootstrap_used"].is_boolean())
                        .map(|row| json!({"mcp_binding":row["mcp_binding"], "mcp_binding_source":row["mcp_binding_source"],
                            "mcp_tools":row["mcp_tools"], "bootstrap_used":row["bootstrap_used"]})).unwrap_or(Value::Null);
                    seats.insert(node.name.clone(), fields);
                }
                if let Ok(native) = &native {
                    brief.model = native["model"].as_str().map(str::to_owned);
                    brief.effort = native["effort"].as_str().map(str::to_owned);
                    if pane_missing { return (brief.with_reason("pane_missing"), None); }
                    brief.runtime_status = native["status"].as_str().unwrap_or("unknown").into();
                    brief.activity = native["activity"].as_str().unwrap_or("unknown").into();
                    brief.health = native["health"].as_str().unwrap_or("unknown").into();
                    brief.observation_reason = match brief.runtime_status.as_str() {
                        "running" if brief.activity != "unknown" && brief.health != "unknown" => None,
                        "running" => Some("activity_or_health_not_observed"),
                        "stopped" => None,
                        _ => Some("native_runtime_not_ready"),
                    };
                    if brief.runtime_status == "running" {
                        brief.tmux_command = native["native_endpoint"].as_str().map(|endpoint| {
                            format!("tmux -S {} attach-session", shell_quote(endpoint))
                        });
                    }
                } else if native.as_ref().err().is_some_and(crate::contract_runtime::backend::authority_is_missing) {
                    brief.observation_reason = Some("native_authority_missing");
                }
                // Activity/health come only from the provider's ownership-fenced
                // surface reader, never PID liveness or a private %0 on old tmux.
                return (brief, None);
            }
            let probe = probes.get(node.endpoint.as_deref().unwrap_or(""));
            let (mut brief, attach) = project_node_with_attach(node, probe);
            #[cfg(unix)]
            if crate::pi_rpc::selected(&registered_scope(state)["agents"][&node.name]) {
                // The terminal supplies only the management address. Output
                // samples this generation once for activity and queue depth.
                return (brief, attach);
            }
            if let (Some(target), Some(Some(sample))) = (&attach, probe) {
                let rows = &registered_scope(state)["agents"];
                let activity = if node.provider.eq_ignore_ascii_case("pi") {
                    pi_session_activity(rows, &node.name)
                } else if parse_provider(&node.provider).is_some_and(is_claude_family) {
                    let activity = claude_activity::session_activity(sample, target, &rows[&node.name]);
                    brief.health = if activity.is_some() { "normal" } else { "unknown" }.into();
                    activity
                } else {
                    return (brief, attach);
                };
                brief.activity = activity.unwrap_or("unknown").into();
                brief.observation_reason = (brief.activity == "unknown" || brief.health == "unknown")
                    .then_some("activity_or_health_not_observed");
            }
            (brief, attach)
        })
        .collect()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// Keep the fixture hooks in their original module scope.
#[cfg(test)]
include!("brief/probe_fixture.rs");
#[cfg(test)]
include!("brief/resolver_fixture.rs");
#[cfg(test)]
mod tests;

#[cfg(test)]
mod native_ps_batch_regressions;
