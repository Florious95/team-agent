//! report_result v2 in the contract crate: its checked-in tool list carries the new five-field
//! schema, and unadvertised compatibility arguments still reach the host's business handler.
mod support;

use serde_json::{json, Value};
use std::collections::BTreeSet;
use support::*;
use team_agent_contract::contract::types::*;
use team_agent_contract::orchestration::{mcp::*, store::*, Error};

fn setup() -> (Sandbox, ContractStore, CallContext) {
    let sandbox = Sandbox::new();
    let mut store = sandbox.store();
    let seat = start(
        &mut store,
        &mut FakeHost::default(),
        &mut FakeIo::new("start"),
        "worker",
    )
    .target;
    let context = CallContext {
        identity: seat.identity.clone(),
        binding_key: seat.binding_key.clone(),
        connection_id: InstanceId::new("connection").unwrap(),
        task_id: "controlled-task".into(),
    };
    (sandbox, store, context)
}

fn report(id: u32, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "report_result", "arguments": arguments}})
}

#[test]
fn v2_mirror_lists_three_tools_with_the_new_report_schema() {
    let contract = tools_contract();
    let tools = contract.as_array().unwrap();
    let required = tools
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap(),
                tool["inputSchema"]["required"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        required,
        [
            ("send_message", json!(["to", "content"])),
            ("report_result", json!(["status", "summary"])),
            ("get_team_status", json!([])),
        ]
    );
    let schema = &tools[1]["inputSchema"];
    let properties = schema["properties"].as_object().unwrap();
    assert_eq!(
        properties
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["status", "summary", "artifacts", "presentation", "task_id"])
    );
    assert_eq!(schema["additionalProperties"], json!(false));
    for field in ["status", "summary", "task_id"] {
        assert_eq!(properties[field]["type"], json!("string"), "{field}");
    }
    assert_eq!(properties["artifacts"]["type"], json!("array"));
    assert_eq!(properties["presentation"]["type"], json!("object"));
    assert_eq!(
        properties["presentation"]["required"],
        json!(["sink", "class"])
    );
}

#[test]
fn v2_tools_list_answers_with_the_mirror() {
    let (_sandbox, mut store, context) = setup();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let response = handle(&mut store, &context, &request).unwrap().unwrap();
    assert_eq!(response["result"]["tools"], tools_contract());
}

#[test]
fn v2_report_arguments_are_left_to_the_host_handler_and_write_nothing_here() {
    let (_sandbox, mut store, context) = setup();
    let old_client = json!({
        "envelope": {"status": "done", "summary": "old client", "custom": 1},
        "changes": [], "tests": [], "risks": [], "next_actions": [], "agent_id": "worker"
    });
    for (id, arguments) in [
        (1, json!({"status": "done", "summary": "new client"})),
        (2, old_client),
        (3, json!({})),
    ] {
        let request = report(id, arguments);
        assert_eq!(
            handle(&mut store, &context, &request),
            Err(Error::Invalid("direct business handler required"))
        );
        assert!(
            authorize_direct_call(&mut store, &context, &request).is_ok(),
            "{request}"
        );
    }
    assert!(store.protocol_facts().unwrap().is_empty());
}