//! A live fake seat receives direct input; its explicit MCP report is readable without collect.
use crate::framework::*;
use serde_json::json;
use team_agent_contract::host::process::process_birth_identity;
#[path = "../../support/mcp_sim_harness.rs"]
#[allow(dead_code)]
mod mcp_sim_harness;
pub(super) use mcp_sim_harness::mcp_stdio_command;

/// After observing input on the real fake worker, run the supplemental
/// stdio server under a live carrier in that same test-owned pane.
pub(super) fn bind_worker_mcp(ws: &TestWorkspace, agent: &str) -> String {
    let state = ws.read_state();
    let owner = state["active_team_key"].as_str().unwrap();
    let socket = std::path::Path::new(state["tmux_socket"].as_str().unwrap());
    ws.register_owned_tmux_socket(socket);
    let pane = state["teams"][owner]["agents"][agent]["pane_id"]
        .as_str()
        .unwrap();
    mcp_sim_harness::bind_fixture_pane(ws.path(), owner, agent, socket, pane, None);
    // respawn-pane preserves the pane ID, not the process birth identity.
    ws.mutate_agent_everywhere(agent, |row| {
        let pid = u32::try_from(row["pane_pid"].as_u64().unwrap()).unwrap();
        row["pane_birth_identity"] = process_birth_identity(pid)
            .expect("live MCP carrier")
            .into();
    });
    owner.to_owned()
}

#[test]
fn send_001_delivers_to_fake_worker() {
    let ws = TestWorkspace::new("send001").with_fake_spec(&["a"]);
    let workspace = ws.path().to_str().unwrap();
    let quick = run_ta(&ws, &["start", "--workspace", workspace, "--json"]);
    assert!(quick.is_success(), "{} {}", quick.stdout, quick.stderr);
    let token = "SEND001_DIRECT_INPUT";
    let send = run_ta(
        &ws,
        &[
            "send",
            "--detail",
            "a",
            token,
            "--workspace",
            workspace,
            "--json",
        ],
    );
    assert!(send.is_success(), "{} {}", send.stdout, send.stderr);
    assert_physical_input(&ws, &send.json(), token);

    let owner = bind_worker_mcp(&ws, "a");
    let mut worker = mcp_sim_harness::spawn_mcp_client(ws.path(), "a", &owner);
    let report = worker.call_tool(
        "report_result",
        json!({"summary": token, "status": "success",
        "tests": [{"command": "physical receipt", "status": "passed"}]}),
    );
    assert!(!report.is_error, "{}", report.body);
    let inbox = run_ta(
        &ws,
        &["inbox", "leader", "--workspace", workspace, "--json"],
    );
    assert!(inbox.is_success());
    let records = inbox.json();
    let record = records["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["message_id"] == report.body["message_id"])
        .unwrap();
    assert_eq!(record["content"], token);
    assert_eq!(record["envelope"]["task_id"], "manual");
    assert_eq!(record["envelope"]["agent_id"], "a");
    assert_eq!(record["kind"], "result");
    assert_eq!(
        run_ta(
            &ws,
            &["inbox", "leader", "--workspace", workspace, "--json"]
        )
        .stdout,
        inbox.stdout
    );
    let _ = run_ta(
        &ws,
        &[
            "stop",
            "--workspace",
            workspace,
            "--json",
        ],
    );
}
