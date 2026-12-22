//! report_result v2 over the real stdio server and a live leader pane: a refused report is neither
//! stored nor shown to the leader, and the worker corrects it on the same connection.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/mcp_sim_harness.rs"]
#[allow(dead_code)]
mod sim;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use serial_test::serial;

const REQUIRED: &str =
    "report_result requires non-empty string status and summary; missing or invalid: ";
const CONFLICT: &str = "report_result got conflicting values in envelope and arguments: ";

struct Session {
    client: sim::McpClient,
    harness: sim::McpSimHarness,
    _env: HermeticTestEnv,
}

impl Session {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(tag);
        let harness = sim::McpSimHarness::new();
        harness.bind_leader_receiver_to_team("teamA");
        let client = harness.spawn_mcp_client("worker_a", "teamA");
        Self {
            client,
            harness,
            _env: env,
        }
    }

    fn records(&self) -> Vec<Value> {
        let workspace = self.harness.workspace_path();
        if !workspace.join(".team/inbox").exists() {
            return Vec::new();
        }
        team_agent::inbox_store::read(workspace, "leader", 64, Some("teamA")).unwrap()["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Every refused summary carries the marker, so any leak would be visible in the pane.
    fn refuse(&mut self, marker: &str, arguments: Value, message: &str) {
        let before = self.records();
        let call = self.client.call_tool("report_result", arguments);
        assert!(call.is_error, "{}", call.body);
        assert_eq!(call.raw["result"]["isError"], json!(true));
        assert_eq!(
            call.body["reason"],
            json!("invalid_tool_arguments"),
            "{}",
            call.body
        );
        assert_eq!(call.body["exc_type"], json!("ValueError"), "{}", call.body);
        assert_eq!(call.body["message"], json!(message));
        assert_eq!(
            self.records(),
            before,
            "a refused report must not reach the inbox"
        );
        self.harness.drive_delivery_once();
        assert!(
            !self.harness.pane_text("leader").contains(marker),
            "the leader must not be notified"
        );
    }

    fn accept(&mut self, marker: &str, arguments: Value) -> Value {
        let before = self.records().len();
        let call = self.client.call_tool("report_result", arguments);
        assert!(!call.is_error, "{}", call.body);
        let records = self.records();
        assert_eq!(
            records.len(),
            before + 1,
            "only the corrected report is added"
        );
        let record = records.last().unwrap();
        assert_eq!(record["message_id"], call.body["message_id"]);
        assert_eq!(record["sender"], json!("worker_a"));
        assert_eq!(record["kind"], json!("result"));
        self.harness.drive_delivery_once();
        let shown = self.harness.pane_text("leader").contains(marker);
        match call.body["status"].as_str() {
            Some("reported") => assert!(shown, "a live report is visible to the leader"),
            Some("stored") => assert!(!shown, "a stored report does not claim display"),
            other => panic!("unexpected report status {other:?}: {}", call.body),
        }
        record["envelope"].clone()
    }
}

#[test]
#[serial(env)]
fn v2_stdio_missing_values_are_refused_then_corrected_on_the_same_connection() {
    let mut session = Session::new("rr2-stdio-required");
    let marker = "RR2_REQUIRED_MARKER";
    session.refuse(
        marker,
        json!({"summary": marker}),
        &format!("{REQUIRED}status"),
    );
    session.refuse(
        marker,
        json!({"summary": marker, "status": null}),
        &format!("{REQUIRED}status"),
    );
    session.refuse(
        marker,
        json!({"summary": "  ", "status": "success"}),
        &format!("{REQUIRED}summary"),
    );
    session.refuse(marker, json!({}), &format!("{REQUIRED}status, summary"));
    let stored = session.accept(marker, json!({"summary": marker, "status": "success"}));
    assert_eq!(
        (&stored["status"], &stored["summary"]),
        (&json!("success"), &json!(marker))
    );
}

#[test]
#[serial(env)]
fn v2_stdio_conflicts_and_bad_lists_are_refused_then_corrected_on_the_same_connection() {
    let mut session = Session::new("rr2-stdio-conflict");
    let marker = "RR2_CONFLICT_MARKER";
    session.refuse(
        marker,
        json!({"status": "success", "envelope": {"status": "failed", "summary": marker}}),
        &format!("{CONFLICT}status"),
    );
    session.refuse(
        marker,
        json!({"status": "failed", "summary": marker, "envelope": {"summary": format!("{marker} differs")}}),
        &format!("{CONFLICT}summary"),
    );
    session.refuse(
        marker,
        json!({"status": "failed", "summary": marker, "artifacts": "report.md"}),
        "report_result list arguments must be arrays: artifacts",
    );
    session.refuse(
        marker,
        json!({"status": "failed", "summary": marker, "envelope": "report.md"}),
        "report_result envelope must be an object",
    );
    let artifacts = json!([{"path": "report.md"}]);
    let stored = session.accept(
        marker,
        json!({"status": "failed", "summary": marker, "artifacts": artifacts}),
    );
    assert_eq!(stored["status"], json!("failed"));
    assert_eq!(stored["artifacts"], artifacts);
}

#[test]
#[serial(env)]
fn v2_stdio_lists_five_fields_while_old_style_reports_stay_lossless() {
    let mut session = Session::new("rr2-stdio-old-client");
    let listed = session.client.tools_list();
    let report = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "report_result")
        .unwrap();
    let mut fields = report["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    fields.sort();
    assert_eq!(
        fields,
        ["artifacts", "presentation", "status", "summary", "task_id"]
    );
    assert_eq!(
        report["inputSchema"]["required"],
        json!(["status", "summary"])
    );

    let marker = "RR2_OLD_CLIENT_MARKER";
    let changes = json!([{"path": "src/lib.rs", "description": "edited"}]);
    let tests = json!([{"command": "cargo test", "status": "passed"}]);
    let stored = session.accept(
        marker,
        json!({
            "envelope": {"status": "done", "summary": marker, "custom": {"kept": [1, null, "β"]}},
            "changes": changes, "tests": tests
        }),
    );
    assert_eq!(stored["status"], json!("done"), "done is never rewritten");
    assert_eq!(stored["custom"], json!({"kept": [1, null, "β"]}));
    assert_eq!((&stored["changes"], &stored["tests"]), (&changes, &tests));
}