//! The worker's side of --task and --report-status over the real stdio server: a refused report is
//! corrected on the same connection, and the leader sees only what was accepted.
//! Written blind from cli:e2e-commands-the-leader-sends-a-task-to-a-named-teammate.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/mcp_sim_harness.rs"]
#[allow(dead_code)]
mod sim;
#[path = "support/task_report.rs"]
mod task_report;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use serial_test::serial;
use std::process::Command;

const TEAM: &str = "teamA";
const SEAT: &str = "worker_a";

struct Session {
    client: sim::McpClient,
    harness: sim::McpSimHarness,
    _env: HermeticTestEnv,
}

impl Session {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(tag);
        let harness = sim::McpSimHarness::new();
        harness.bind_leader_receiver_to_team(TEAM);
        let client = harness.spawn_mcp_client(SEAT, TEAM);
        Self {
            client,
            harness,
            _env: env,
        }
    }

    fn assign(&self, body: &str, extra: &[&str]) {
        let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args([
                "send",
                SEAT,
                body,
                "--team",
                TEAM,
                "--detail",
                "--json",
                "--workspace",
            ])
            .arg(self.harness.workspace_path())
            .args(extra)
            .current_dir(self.harness.workspace_path())
            .output()
            .unwrap();
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        assert_eq!(receipt["submission"], json!("physical"), "{out:?}");
    }

    fn results(&self) -> Vec<Value> {
        task_report::results(self.harness.workspace_path(), TEAM)
    }

    fn refuse(&mut self, arguments: Value, marker: &str, message: &str) {
        let before = self.results();
        let call = self.client.call_tool("report_result", arguments);
        assert_eq!(call.raw["result"]["isError"], json!(true), "{}", call.body);
        assert_eq!(
            call.body["reason"],
            json!("invalid_tool_arguments"),
            "{}",
            call.body
        );
        assert_eq!(call.body["exc_type"], json!("ValueError"), "{}", call.body);
        assert_eq!(call.body["message"], json!(message));
        assert_eq!(self.results(), before, "nothing is stored");
        self.harness.drive_delivery_once();
        assert_eq!(
            self.harness.pane_contains_count("leader", marker),
            0,
            "the leader is not notified"
        );
    }

    fn report(&mut self, arguments: Value) -> Value {
        let call = self.client.call_tool("report_result", arguments);
        assert!(!call.is_error, "{}", call.body);
        self.harness.drive_delivery_once();
        call.body
    }
}

#[test]
#[serial(env)]
fn a_worker_corrects_a_forbidden_status_and_a_missing_id_in_the_same_turn() {
    let mut session = Session::new("task-stdio");
    session.assign("do K", &["--task", "K", "--report-status", "done,failed"]);
    let report = |status: &str| json!({"status": status, "summary": "K_MARKER"});
    session.refuse(
        report("success"),
        "K_MARKER",
        r#"report_result status "success" is not allowed for task "K"; allowed: "done", "failed""#,
    );
    // A second task arrives while the worker is still busy with the first.
    session.assign("do J", &["--task", "J"]);
    session.refuse(
        report("done"),
        "K_MARKER",
        r#"report_result requires task_id because several tasks are open: "K" ("do K"), "J" ("do J")"#,
    );
    let mut corrected = report("done");
    corrected["task_id"] = json!("K");
    let filed = session.report(corrected);
    assert_eq!(filed["task_id"], json!("K"), "{filed}");
    assert_eq!(session.results().len(), 1, "one result after two refusals");
    assert!(
        session.harness.pane_contains_count("leader", "K_MARKER") > 0,
        "the leader sees it"
    );
    let other = session.report(json!({"status": "any word", "summary": "J_MARKER"}));
    assert_eq!(other["task_id"], json!("J"), "{other}");
    assert_eq!(session.results().len(), 2);
}

#[test]
#[serial(env)]
fn a_reopened_task_gets_a_second_identical_result_and_a_retry_gets_none() {
    let mut session = Session::new("task-stdio-reopen");
    let report = json!({"status": "done", "summary": "SAME_WORDS"});
    session.assign("do K", &["--task", "K"]);
    let first = session.report(report.clone());
    let shown = session.harness.pane_contains_count("leader", "SAME_WORDS");
    assert!(shown > 0, "the leader sees the first round");
    session.assign("K needs a correction", &["--task", "K"]);
    let second = session.report(report.clone());
    assert_ne!(first["message_id"], second["message_id"]);
    assert_eq!(session.results().len(), 2);
    assert_eq!(
        session.harness.pane_contains_count("leader", "SAME_WORDS"),
        2 * shown
    );
    let retry = session.report(report);
    assert_eq!(retry["message_id"], second["message_id"]);
    assert_eq!(retry["duplicate"], json!(true), "{retry}");
    assert_eq!(session.results().len(), 2);
    assert_eq!(
        session.harness.pane_contains_count("leader", "SAME_WORDS"),
        2 * shown
    );
}
