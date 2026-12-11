//! The contract Pi extension's `# Team Agent MCP wire binding` prompt section names only
//! `send_message` and `get_team_status`, like the legacy Pi binding and the compiled worker prompt;
//! `report_result` stays registered and callable. The extension is executed under `node` with a
//! stand-in Pi host that offers native MCP registration, so the section is the one Pi would append.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::Value;
use std::collections::BTreeMap;
use team_agent_contract::contract::types::*;
use team_agent_contract::providers::pi::{McpStdio, PiAdapter};

const DRIVER: &str = r#"
import ext from "./team-agent-mcp.mjs";
const names = ["send_message", "report_result", "get_team_status"].map((t) => `mcp__team_orchestrator__${t}`);
const handlers = {};
const registered = [];
const pi = {
  on(event, fn) { handlers[event] = fn; },
  registerMcpServer(name, definition) { registered.push({ name, definition }); },
  unregisterMcpServer() {},
  getCommands() { return [{ source: "extension", sourceInfo: { path: "builtin:mcp" } }]; },
  getAllTools() { return names.map((name) => ({ name, namespace: { name: "mcp__team_orchestrator" }, exposure: "direct" })); },
  getActiveTools() { return names; },
};
const ctx = { abort() {}, shutdown() {} };
ext(pi);
await handlers.session_start({}, ctx);
const result = await handlers.before_agent_start({ systemPrompt: "BASE PROMPT" }, ctx);
process.stdout.write(JSON.stringify({ systemPrompt: result.systemPrompt, registered }));
process.exit(0);
"#;

fn run_extension() -> Value {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ta-pi-wire-{}-{serial}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let adapter = PiAdapter::new(McpStdio {
        executable: "/fake/candidate".into(),
        arguments: vec!["contract-mcp".into()],
        environment: BTreeMap::new(),
    })
    .unwrap();
    let owner = InstanceIdentity {
        scope: ScopeId::new("scope").unwrap(),
        seat: SeatId::new("worker").unwrap(),
        instance: InstanceId::new("instance").unwrap(),
        generation: Generation(1),
    };
    let extension = adapter.mcp_resource(owner, root.clone()).unwrap().contents;
    std::fs::write(root.join("team-agent-mcp.mjs"), extension).unwrap();
    std::fs::write(root.join("driver.mjs"), DRIVER).unwrap();
    let output = std::process::Command::new("node")
        .arg(root.join("driver.mjs"))
        .current_dir(&root)
        .output()
        .expect("node must be on PATH to execute the owned Pi extension");
    let _ = std::fs::remove_dir_all(&root);
    assert!(output.status.success(), "the extension ran: {}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn wire_section(result: &Value) -> String {
    let prompt = result["systemPrompt"].as_str().unwrap();
    let start = prompt.find("# Team Agent MCP wire binding").expect("the binding section is appended");
    prompt[start..].to_owned()
}

#[test]
fn r_wire_binding_section_never_names_report_result() {
    let section = wire_section(&run_extension());
    assert!(
        !section.contains("report_result"),
        "pi_tui wire binding: the section names only send_message and get_team_status, never report_result; got:\n{section}"
    );
}

#[test]
fn g_wire_binding_section_names_send_message_and_get_team_status() {
    let section = wire_section(&run_extension());
    for tool in ["mcp__team_orchestrator__send_message", "mcp__team_orchestrator__get_team_status"] {
        assert!(section.contains(tool), "the section names {tool}:\n{section}");
    }
}

#[test]
fn g_report_result_stays_registered() {
    let result = run_extension();
    let registered = result["registered"].as_array().unwrap();
    assert_eq!(registered.len(), 1, "one owned server registration: {result}");
    assert_eq!(registered[0]["name"], "team_orchestrator");
    let exposure = registered[0]["definition"]["toolExposure"].as_object().unwrap();
    let mut tools: Vec<&str> = exposure.keys().map(String::as_str).collect();
    tools.sort_unstable();
    assert_eq!(tools, ["get_team_status", "report_result", "send_message"], "all three tools stay registered: {result}");
}
