//! Read-only status: native runtime samples plus accepted launch model/effort.
//!
//! This intentionally does not reuse RuntimeSnapshot: the legacy snapshot reads
//! coordinator/db/history and carries diagnostic fields that are outside the
//! status brief contract.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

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
            let (mut brief, attach) = project_node_with_attach(node, probes.get(node.endpoint.as_deref().unwrap_or("")));
            #[cfg(unix)]
            if crate::pi_rpc::selected(&registered_scope(state)["agents"][&node.name]) {
                // The terminal supplies only the management address. Output
                // samples this generation once for activity and queue depth.
                return (brief, attach);
            }
            if brief.runtime_status == "running" && node.provider.eq_ignore_ascii_case("pi") && brief.activity != "idle" {
                let rows = &registered_scope(state)["agents"];
                brief.activity = pi_session_activity(rows, &node.name).unwrap_or("unknown").into();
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

// Keep the fixture hooks and inline tests in their original module scope.
#[cfg(test)]
include!("brief/probe_fixture.rs");
#[cfg(test)]
include!("brief/resolver_fixture.rs");
#[cfg(test)]
mod tests;

#[cfg(test)]
mod native_ps_batch_regressions {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;

    fn registered(endpoint: &str, pane: &str) -> RegisteredNode {
        RegisteredNode {
            name: format!("{endpoint}-{pane}"),
            provider: "pi".into(),
            model: Some("fixture-model".into()),
            effort: Some("high".into()),
            endpoint: Some(endpoint.into()),
            session: Some("hp".into()),
            window: Some("w".into()),
            pane: Some(pane.into()),
            lifecycle: None,
        }
    }

    #[test]
    fn issue338_unknown_status_has_reason_and_same_scope_next_action() {
        let state = json!({
            "team_key": "scoped-team", "session_name": "sess",
            "agents": {"worker": {"provider": "pi", "status": "running"}}
        });
        let status = status_brief_scoped(Path::new("/owned/workspace with spaces"), &state, None);
        let node = &status["nodes"][0];
        assert_eq!(node["runtime_status"], "unknown");
        assert_eq!(node["observation_reason"], "endpoint_unregistered");
        let action = node["next_action"].as_str().unwrap();
        assert!(action.contains("--workspace '/owned/workspace with spaces'"));
        assert!(action.contains("--team 'scoped-team'"));
        assert!(action.contains("doctor"));
        assert!(!action.contains("restart"));
    }

    #[test]
    fn issue338_confirmed_zombie_is_not_reported_as_unexplained_unknown() {
        let node = registered("e1", "%7");
        let probe = sample_native_panes("hp\tw\t%7\t123\tpi\n", "e1", std::slice::from_ref(&node), |_| {
            BTreeMap::from([(123, ProcessSnapshot { zombie: true })])
        });
        let value = project_node(&node, Some(&Some(probe))).into_json();
        assert_eq!(value["runtime_status"], "unknown");
        assert_eq!(value["observation_reason"], "pane_process_exited");
        assert!(value["tmux_command"].is_null());
    }

    #[test]
    fn eight_panes_use_one_endpoint_query() {
        let registered = (0..8)
            .map(|i| registered("e1", &format!("%{i}")))
            .collect::<Vec<_>>();
        let panes = (0..8)
            .map(|i| format!("hp\tw\t%{i}\t{}\tpi\n", 100 + i))
            .collect::<String>();
        let rows = (0..8)
            .map(|i| format!("{} 1 S pi\n", 100 + i))
            .collect::<String>();
        let mut calls = Vec::new();
        let result = sample_native_panes(&panes, "e1", &registered, |pids| {
            calls.push(pids.iter().copied().collect::<Vec<_>>());
            parse_process_snapshots(rows.as_bytes(), pids)
        });
        assert_eq!(calls, vec![(100..108).collect::<Vec<_>>()]);
        assert_eq!(result.nodes.len(), 8);
        assert!(result.nodes.iter().all(|node| node.provider == "pi"
            && node.activity == "working"
            && node.health == "normal"));
    }

    #[test]
    fn pid_deduplication_and_command_preserve_the_privacy_whitelist() {
        let mut calls = Vec::new();
        let result = sample_native_panes(
            "hp\tw\t%1\t11\tsh\nhp\tw\t%2\t011\tsh\n",
            "e1",
            &[],
            |pids| {
                calls.push(pids.iter().copied().collect::<Vec<_>>());
                parse_process_snapshots(b"11 1 S sh\n", pids)
            },
        );
        assert_eq!(calls, vec![vec![11]]);
        assert_eq!(result.nodes.len(), 2);
        let pids = BTreeSet::from([22, 11]);
        let command = process_snapshot_command(&pids);
        assert_eq!(command.get_program(), "ps");
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec!["-o", "pid=,ppid=,stat=,comm=", "-p", "11,22"]
        );
        let command = process_snapshot_command(&BTreeSet::from([11]));
        assert_eq!(command.get_args().last().unwrap(), "11");
    }

    #[cfg(unix)]
    #[test]
    fn native_ps_partial_selection_preserves_a_live_pid() {
        let pid = std::process::id();
        // Darwin ps rejects i32::MAX as invalid syntax; use a real exited PID.
        let mut exited = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = exited.id();
        assert!(exited.wait().unwrap().success());
        let requested = BTreeSet::from([pid, dead_pid]);
        let command = process_snapshot_command(&requested);
        // Absolute ps avoids unrelated PATH-fixture mutation in parallel unit tests.
        let output = Command::new("/bin/ps")
            .args(command.get_args())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "partial PID selection must not poison the live row"
        );
        let snapshots = parse_process_snapshots(&output.stdout, &requested);
        assert!(!snapshots.get(&pid).unwrap().zombie);
        assert!(!snapshots.contains_key(&(i32::MAX as u32)));
    }

    #[test]
    fn single_pane_keeps_its_native_health_and_activity() {
        let registered = vec![registered("e1", "%1")];
        let result = sample_native_panes("hp\tw\t%1\t11\tsh\n", "e1", &registered, |pids| {
            assert_eq!(pids, &BTreeSet::from([11]));
            parse_process_snapshots(b"11 1 S sh\n", pids)
        });
        assert_eq!(result.nodes.len(), 1);
        assert_eq!(result.nodes[0].provider, "pi");
        assert_eq!(result.nodes[0].activity, "idle");
        assert_eq!(result.nodes[0].health, "normal");
    }

    #[test]
    fn missing_rows_and_zombies_omit_only_their_panes() {
        let panes = "hp\tw\t%1\t11\tsh\nhp\tw\t%2\t22\tpi\nhp\tw\t%3\t33\tpi\nhp\tw\t%4\t\tsh\n";
        let result = sample_native_panes(panes, "e1", &[], |pids| {
            parse_process_snapshots(b"22 1 Z+ dead\n11 1 S sh\n999 1 S unrelated\n33 1\n", pids)
        });
        assert_eq!(
            result
                .nodes
                .iter()
                .map(|node| node.pane.as_str())
                .collect::<Vec<_>>(),
            vec!["%1", "%4"]
        );
        assert!(result
            .nodes
            .iter()
            .all(|node| node.activity == "idle" && node.health == "normal"));
    }

    #[test]
    fn empty_or_invalid_pid_sets_do_not_run_ps() {
        let panes = "hp\tw\t%1\t\tsh\nhp\tw\t%2\t0\tsh\nhp\tw\t%3\t1,2\tsh\nhp\tw\t%4\t4294967295\tsh\n\tw\t%5\t99\tsh\n";
        let result = sample_native_panes(panes, "e1", &[], |_| {
            panic!("no valid PID means no ps query")
        });
        assert_eq!(result.nodes.len(), 1);
        assert_eq!(result.nodes[0].pane, "%1");
        assert_eq!(result.nodes[0].health, "normal");
    }

    #[test]
    fn snapshot_failure_and_endpoint_results_are_not_shared() {
        let registered = vec![registered("e1", "%1"), registered("e2", "%1")];
        let mut calls = Vec::new();
        let first = sample_native_panes("hp\tw\t%1\t88\tsh\n", "e1", &registered, |pids| {
            calls.push(("e1", pids.iter().copied().collect::<Vec<_>>()));
            BTreeMap::new()
        });
        let second = sample_native_panes("hp\tw\t%1\t88\tsh\n", "e2", &registered, |pids| {
            calls.push(("e2", pids.iter().copied().collect::<Vec<_>>()));
            parse_process_snapshots(b"88 1 S sh\n", pids)
        });
        assert_eq!(calls, vec![("e1", vec![88]), ("e2", vec![88])]);
        assert!(first.nodes.is_empty());
        assert_eq!(second.nodes.len(), 1);
        let failed = Some(first);
        assert_eq!(
            project_node_with_attach(&registered[0], Some(&failed))
                .0
                .health,
            "unknown"
        );
        let live = Some(second);
        assert_eq!(
            project_node_with_attach(&registered[1], Some(&live))
                .0
                .health,
            "normal"
        );
    }

    #[test]
    fn duplicate_process_rows_cannot_hide_a_zombie() {
        let requested = BTreeSet::from([11]);
        for rows in [
            b"11 1 Z dead\n11 1 S sh\n".as_slice(),
            b"11 1 S sh\n11 1 Z dead\n".as_slice(),
        ] {
            assert!(
                parse_process_snapshots(rows, &requested)
                    .get(&11)
                    .unwrap()
                    .zombie
            );
        }
        assert!(parse_process_snapshots(b"not a process row\n", &requested).is_empty());
    }

    #[test]
    fn json_and_human_keep_nine_fields_without_ps_details() {
        let registered = vec![registered("e1", "%1"), registered("e1", "%2")];
        let probe = Some(sample_native_panes(
            "hp\tw\t%1\t11\tsh\nhp\tw\t%2\t22\tpi\n",
            "e1",
            &registered,
            |pids| {
                parse_process_snapshots(
                    b"22 1 R PRIVATE_COMMAND_DETAIL\n11 1 S PRIVATE_COMMAND_DETAIL\n",
                    pids,
                )
            },
        ));
        let projected = registered
            .iter()
            .map(|node| project_node_with_attach(node, Some(&probe)))
            .collect::<Vec<_>>();
        let keys = BTreeSet::from([
            "name",
            "provider",
            "model",
            "effort",
            "runtime_status",
            "activity",
            "health",
            "session_name",
            "tmux_command",
        ]);
        for (node, _) in &projected {
            let json = node.clone().into_json();
            assert_eq!(
                json.as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>(),
                keys
            );
            assert_eq!(json["model"], "fixture-model");
            assert_eq!(json["effort"], "high");
            assert_eq!(json["runtime_status"], "running");
            assert_eq!(json["health"], "normal");
            assert!(!json.to_string().contains("PRIVATE_COMMAND_DETAIL"));
        }
        let human = format_multi_node_brief(projected);
        let mut lines = human.lines().skip_while(|line| !line.starts_with("NAME\t"));
        assert_eq!(lines.next().unwrap().split('\t').count(), 9);
        assert!(lines.all(|line| line.split('\t').count() == 9));
        assert!(!human.contains("PRIVATE_COMMAND_DETAIL"));
    }
}
