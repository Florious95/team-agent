//! report_result v2 through the public library entry the contract names. Kept apart from the wire
//! suite so that a signature change cannot stop those tests from compiling.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use serial_test::serial;
use team_agent::mcp_server::{TeamOrchestratorTools, ToolErrorReason};
use team_agent::model::ids::{AgentId, TeamKey};

#[test]
#[serial(env)]
fn v2_library_entry_never_fills_in_a_status_or_summary() {
    let env = HermeticTestEnv::enter("rr2-library");
    let workspace = env.workspace("rr2-library");
    team_agent::state::persist::save_runtime_state(
        &workspace,
        &json!({"active_team_key": "teamA", "teams": {"teamA": {"agents": {"worker_a": {"status": "running"}}}}}),
    )
    .unwrap();
    let tools = TeamOrchestratorTools::with_identity(
        &workspace,
        Some(AgentId::new("worker_a")),
        Some(TeamKey::new("teamA")),
    );
    let report = |envelope: Option<&Value>, summary: Option<&str>, status: Option<&str>| {
        tools.report_result_with_presentation(
            envelope, summary, status, None, None, None, None, None, None, None, None,
        )
    };
    let required =
        "report_result requires non-empty string status and summary; missing or invalid: ";
    let conflict = "report_result got conflicting values in envelope and arguments: ";
    let partial = json!({"status": "partial", "summary": "library report"});
    let cases = [
        (None, None, None, format!("{required}status, summary")),
        (
            None,
            Some("library report"),
            None,
            format!("{required}status"),
        ),
        (
            None,
            Some(" "),
            Some("success"),
            format!("{required}summary"),
        ),
        (
            Some(json!({"status": 1})),
            Some("library report"),
            Some("success"),
            format!("{required}status"),
        ),
        (
            Some(json!([])),
            Some("library report"),
            Some("success"),
            "report_result envelope must be an object".into(),
        ),
        (
            Some(partial.clone()),
            None,
            Some("success"),
            format!("{conflict}status"),
        ),
    ];
    for (envelope, summary, status, message) in cases {
        let error = report(envelope.as_ref(), summary, status).expect_err(&message);
        assert_eq!(error.reason, ToolErrorReason::InvalidToolArguments);
        assert_eq!(error.exc_type, "ValueError");
        assert_eq!(error.message, message);
        assert!(
            !workspace.join(".team/inbox").exists(),
            "a refusal stores nothing: {message}"
        );
    }

    let receipt = report(Some(&partial), None, None).expect("a complete envelope is enough");
    let inbox = team_agent::inbox_store::read(&workspace, "leader", 10, Some("teamA")).unwrap();
    let records = inbox["messages"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["message_id"], receipt.fields["message_id"]);
    assert_eq!(records[0]["envelope"]["status"], json!("partial"));
    assert_eq!(records[0]["envelope"]["summary"], json!("library report"));
}