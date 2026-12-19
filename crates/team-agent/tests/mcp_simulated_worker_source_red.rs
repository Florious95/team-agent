#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/mcp_sim_harness.rs"]
pub mod mcp_sim_harness;

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::collections::BTreeSet;

use mcp_sim_harness::{McpSimHarness, McpToolCall};
use serde_json::json;
use team_agent::event_log::EventLog;

// #230 -> #236 N35 obsolete note:
// OLD: idle_reminder_uses_same_leader_delivery_funnel counted idle reminder as one of the
// leader-delivery callers.
// NEW (leader裁决, #236 N35): idle/stuck/deadlock reminders are deleted nag paths; push_idle_reminder
// is intentionally no-op and must not be a leader delivery caller. Keep funnel coverage for
// report_result / send_to_leader / broadcast-to-leader / peer_mirror below.

fn leader_inbox_record(harness: &McpSimHarness, id: &str) -> serde_json::Value {
    let inbox = team_agent::inbox_store::read(harness.workspace_path(), "leader", 64, Some("teamA")).unwrap();
    inbox["messages"].as_array().unwrap().iter()
        .find(|record| record["message_id"] == id).cloned().expect("durable scoped inbox record")
}

fn assert_mcp_tool_success(call: &McpToolCall, context: &str) {
    assert!(
        !call.is_error,
        "{context}: MCP tools/call must not return isError=true; body={} raw={}",
        call.body, call.raw
    );
    assert_eq!(call.body["ok"], true, "{context}: expected success; body={}", call.body);
}


#[test]
fn mcp_harness_uses_same_binary_jsonrpc_trace_and_no_cli_fallback() {
    let harness = McpSimHarness::new();
    let mut worker_a = harness.spawn_mcp_client("worker_a", "teamA");
    let call = worker_a.call_tool(
        "send_message",
        json!({
            "to": "leader",
            "content": "MCP_SIM_TRACE_GUARD_CANARY"
        }),
    );
    let spawn = worker_a.spawn_spec();

    assert!(
        spawn.program.ends_with("team-agent"),
        "I-1: MCP simulation must start the candidate team-agent binary; spawn={spawn:?}"
    );
    assert_eq!(
        spawn.args,
        vec![
            "mcp-server".to_string(),
            "--workspace".to_string(),
            harness.workspace_display()
        ],
        "I-1: MCP simulation entrypoint must be `team-agent mcp-server --workspace <workspace>`; spawn={spawn:?}"
    );
    assert!(
        !spawn.env.keys().any(|key| key.starts_with("TEAM_AGENT_")),
        "I-7: tools must use the actual seat, not an environment claim"
    );
    assert_mcp_tool_success(&call, "real worker's first send");
    assert!(
        spawn
            .args
            .iter()
            .all(|arg| !matches!(arg.as_str(), "fake-worker" | "codex" | "claude")),
        "I-5: MCP simulation must not start provider CLI processes; spawn={spawn:?}"
    );
    let mcp_entry_sources = [
        "src/mcp_server/wire.rs",
        "src/mcp_server/tools.rs",
        "src/mcp_server/types.rs",
    ]
    .into_iter()
    .map(|relative| {
        std::fs::read_to_string(format!("{}/{}", env!("CARGO_MANIFEST_DIR"), relative)).unwrap()
    })
    .collect::<Vec<_>>()
    .join("\n");
    assert!(
        !mcp_entry_sources.contains("Command::new(\"codex\")")
            && !mcp_entry_sources.contains("Command::new(\"claude\")")
            && !mcp_entry_sources.contains("Command::new(\"openai\")")
            && !mcp_entry_sources.contains("anthropic.")
            && !mcp_entry_sources.contains("openai."),
        "I-5/MUST-NOT-13: MCP simulated worker tests exercise only local stdio/tool plumbing; mcp-server must not spawn provider CLIs or call provider SDKs"
    );

    let trace = worker_a.trace_entries();
    assert!(
        worker_a.trace_path().exists() && !trace.is_empty(),
        "I-6: MCP simulation must persist an RPC trace evidence file; path={:?}",
        worker_a.trace_path()
    );
    assert!(
        trace.iter().all(|entry| entry["request"]["jsonrpc"] == json!("2.0")),
        "I-2/I-6: every request in the trace must be JSON-RPC 2.0, not legacy frames; trace={trace:?}"
    );
    assert!(
        trace.iter().any(|entry| {
            entry["request"]["method"] == json!("tools/call")
                && entry["request"]["params"]["name"] == json!("send_message")
        }),
        "I-2/I-6: worker-as-source coverage must include a JSON-RPC tools/call trace; trace={trace:?}"
    );

    let test_source = include_str!("mcp_simulated_worker_source_red.rs");
    let harness_source = include_str!("support/mcp_sim_harness.rs");
    assert!(
        !test_source.contains(concat!("insert", " into messages"))
            && !harness_source.contains(concat!("insert", " into messages"))
            && !test_source.contains(concat!("--", "from"))
            && !harness_source.contains(concat!("--", "from"))
            && !test_source.contains(concat!(".arg(", "\"send\"", ")"))
            && !harness_source.contains(concat!(".arg(", "\"send\"", ")")),
        "I-6: MCP simulation tests must not fake worker-as-source via direct DB INSERT or CLI sender fallback"
    );
    assert_mcp_tool_success(&call, "I-2/I-6 JSON-RPC worker send trace guard");
}

#[test]
fn mcp_stdio_case_matrix_does_not_replace_subscription_cases() {
    // Check the actual seats exposed over stdio, not two lists of case IDs defined here.
    let harness = McpSimHarness::new();
    let mut worker = harness.spawn_mcp_client("worker_a", "teamA");
    let status = worker.call_tool("get_team_status", json!({}));
    assert_mcp_tool_success(&status, "simulated worker roster");
    let agents = status.body["agents"].as_object().expect("team roster");
    assert!(agents.contains_key("worker_a"));
    for (name, agent) in agents {
        assert_eq!(agent["provider"], "fake", "{name} must be a simulated worker");
    }
}

#[test]
fn copied_environment_does_not_grant_an_unrelated_process_a_live_workers_inbox() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let harness = McpSimHarness::new();
    let ws = harness.workspace_path();
    let state = harness.state_value();
    let seat = &state["teams"]["teamA"]["agents"]["worker_a"];
    let mut server = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .current_dir(ws)
        .args(["mcp-server", "--workspace", "."])
        .env_clear()
        // Tool calls run the `team-agent` on PATH: the build under test.
        .env(
            "PATH",
            hermetic_guard::path_with_test_binary(std::env::var_os("PATH")),
        )
        .env("HOME", ws)
        .env("TEAM_AGENT_ID", "worker_a")
        .env("TEAM_AGENT_AGENT_ID", "worker_a")
        .env("TEAM_AGENT_WORKSPACE", ws)
        .env("TEAM_AGENT_OWNER_TEAM_ID", "teamA")
        .env("TEAM_AGENT_CALLER_PROVIDER", "fake")
        .env(
            "TEAM_AGENT_CALLER_PANE_ID",
            seat["pane_id"].as_str().unwrap(),
        )
        .env(
            "TEAM_AGENT_CALLER_TMUX_ENDPOINT",
            state["tmux_socket"].as_str().unwrap(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"send_message","arguments":{"to":"leader","mailbox":true,"content":"COPIED_ENV"}}});
    writeln!(server.stdin.take().unwrap(), "{request}").unwrap();
    let output = server.wait_with_output().unwrap();
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(!ws.join(".team/inbox").exists());
}

#[test]
fn long_lived_worker_service_cannot_send_after_its_seat_is_replaced() {
    let harness = McpSimHarness::new();
    let mut client = harness.spawn_mcp_client("worker_a", "teamA");
    assert_mcp_tool_success(
        &client.call_tool("get_team_status", json!({})),
        "initial owner",
    );
    let path = harness.workspace_path().join(".team/runtime/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for key in ["pane_id", "pane_pid"] {
        let replacement = state["teams"]["teamA"]["agents"]["worker_b"][key].clone();
        state["teams"]["teamA"]["agents"]["worker_a"][key] = replacement.clone();
        if state["agents"]["worker_a"].is_object() {
            state["agents"]["worker_a"][key] = replacement;
        }
    }
    let snapshot = path.with_extension("replacement");
    std::fs::write(&snapshot, serde_json::to_vec(&state).unwrap()).unwrap();
    std::fs::rename(snapshot, path).unwrap();
    let reply = client.call_tool(
        "send_message",
        json!({"to":"leader","mailbox":true,"content":"STALE_SERVICE"}),
    );
    assert!(
        reply.is_error,
        "superseded tool server retained authority: {}",
        reply.body
    );
    assert!(!harness.workspace_path().join(".team/inbox").exists());
}

#[test]
fn missing_identity_labels_status_refusals_but_blocks_reports() {
    let harness = McpSimHarness::new();
    // This pane exists but has no registered member or attached leader.
    let mut client = harness.spawn_mcp_client("team_b_leader", "");
    let unbound = client.call_tool("get_team_status", json!({"team_id": "teamB"}));
    assert!(unbound.is_error, "{}", unbound.body);
    assert_eq!(unbound.body["reason"], "mcp.scope_refused");
    assert_eq!(unbound.body["exc_type"], "McpScopeRefused");
    assert_eq!(
        unbound.body["hint"],
        "verified owner team is required for multi-team MCP"
    );

    // An explicit scope override is audited even without a captured owner.
    let status = client.call_tool(
        "get_team_status",
        json!({"team_id": "teamB", "scope": "workspace"}),
    );
    assert!(status.is_error, "{}", status.body);
    assert_eq!(status.body["reason"], "mcp.scope_refused");
    assert_eq!(status.body["agent_id"], "unknown");
    let events = EventLog::new(harness.workspace_path()).tail(32).unwrap();
    assert!(events
        .iter()
        .any(|event| event["event"] == "mcp.scope_refused"
            && event["reason"] == "scope_refused"
            && event["message"] == unbound.body["hint"]));
    assert!(events
        .iter()
        .any(|event| event["event"] == "mcp.scope_refused"
            && event["reason"] == "rpc_scope_override"
            && event["tool"] == "get_team_status"
            && event["requested_team"] == "teamB"
            && event["agent_id"] == "unknown"));

    let report = client.call_tool("report_result", json!({"summary": "no identity"}));
    assert!(report.is_error, "{}", report.body);
    assert_eq!(report.body["exc_type"], "IdentityError");
    assert_eq!(report.body["expected_agent_id"], "<missing>");
    assert!(!harness.workspace_path().join(".team/inbox").exists());
}

#[test]
fn n31_n32_source_guard_has_no_report_result_queue_or_fallback_success_path() {
    let Ok(leader_receiver) = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/messaging/leader_receiver.rs"
    )) else {
        return;
    };
    assert!(
        !leader_receiver.contains("DeliveryStatus::FallbackLog")
            && !leader_receiver.contains("fallback_inbox"),
        "I-4: fallback inbox may be diagnostic only and must not be returned as successful delivery"
    );
}

#[test]
fn mcp_worker_send_to_leader_uses_live_leader_receiver_not_refusal_or_fallback() {
    let harness = McpSimHarness::new();
    let mut worker_a = harness.spawn_mcp_client("worker_a", "teamA");
    let canary = "MCP_SIM_SEND_MESSAGE_CANARY";
    let call = worker_a.call_tool("send_message", json!({"to": "leader", "content": canary}));
    assert_mcp_tool_success(&call, "send_message(to=leader)");
    assert_eq!(call.body["delivery"], "physical", "{}", call.body);
    let record = leader_inbox_record(&harness, call.body["message_id"].as_str().unwrap());
    assert_eq!(record["sender"], "worker_a");
    assert_eq!(record["team"], "teamA");
    assert_eq!(record["content"], canary);
    assert!(harness.message_rows_containing(canary).is_empty(), "no coordinator queue");
    assert!(harness.pane_contains_count("leader", canary) >= 1);
    assert_eq!(harness.pane_contains_count("worker_a", canary), 0);
    assert_eq!(harness.pane_contains_count("team_b_leader", canary), 0);
}

#[test]
fn mcp_worker_report_result_is_leader_visible_once_not_queued_only() {
    let harness = McpSimHarness::new();
    let mut worker_a = harness.spawn_mcp_client("worker_a", "teamA");
    let canary = "MCP_SIM_REPORT_RESULT_CANARY";
    let call = worker_a.call_tool("report_result", json!({
        "task_id": "task_mcp", "agent_id": "worker_a", "status": "success", "summary": canary
    }));
    assert_mcp_tool_success(&call, "report_result");
    let record = leader_inbox_record(&harness, call.body["message_id"].as_str().unwrap());
    assert_eq!(record["sender"], "worker_a");
    assert_eq!(record["team"], "teamA");
    assert_eq!(record["kind"], "result");
    assert_eq!(record["envelope"]["task_id"], "task_mcp");
    assert_eq!(record["envelope"]["agent_id"], "worker_a");
    assert_eq!(record["envelope"]["summary"], canary);
    assert_eq!(harness.scheduled_event_count(), 0);
    assert!(harness.message_rows_containing(canary).is_empty());
    if call.body["status"] == "reported" {
        assert!(harness.pane_contains_count("leader", canary) >= 1);
    } else {
        assert_eq!(call.body["status"], "stored");
        assert!(call.body["delivery_error"].as_str().is_some());
        assert_eq!(harness.pane_contains_count("leader", canary), 0);
    }
    assert_eq!(harness.pane_contains_count("worker_a", canary), 0);
    assert_eq!(harness.pane_contains_count("team_b_leader", canary), 0);
}

#[test]
fn mcp_worker_broadcast_fans_out_to_team_peers_without_sender_or_leader_mirror() {
    let harness = McpSimHarness::new();
    let mut worker_a = harness.spawn_mcp_client("worker_a", "teamA");
    let canary = "MCP_SIM_BROADCAST_CANARY";
    let call = worker_a.call_tool("send_message", json!({"to": "*", "content": canary}));
    assert_mcp_tool_success(&call, "broadcast");
    let results = call.body["results"].as_array().expect("per-recipient physical outcomes");
    let recipients = results.iter().map(|row| row["recipient"].as_str().unwrap()).collect::<BTreeSet<_>>();
    assert_eq!(recipients, ["worker_b", "worker_c"].into_iter().collect());
    for row in results { assert_eq!(row["delivery"], "physical", "{row}"); }
    assert!(harness.message_rows_containing(canary).is_empty());
    let inbox = team_agent::inbox_store::read(harness.workspace_path(), "leader", 64, Some("teamA")).unwrap();
    let records = inbox["messages"].as_array().unwrap();
    assert!(records.is_empty(), "peer broadcast must not create a leader mirror");
    assert_eq!(harness.pane_contains_count("leader", canary), 0);
    for recipient in ["worker_b", "worker_c"] {
        assert!(harness.pane_contains_count(recipient, canary) >= 1);
    }
    assert_eq!(harness.pane_contains_count("worker_a", canary), 0);
    assert_eq!(harness.pane_contains_count("team_b_leader", canary), 0);
}


