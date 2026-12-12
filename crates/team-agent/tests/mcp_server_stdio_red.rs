#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::io::Write as _;
use std::process::{Command, Stdio};

fn tmp_ws(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("ta-rs-mcp-stdio-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

// A short write cut through the final Unicode scalar in the request.
const TRUNCATED: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"name\":\"\xe4\xb8";

fn truncated_request(mode: &str, suffix: &[u8]) -> std::process::Output {
    let ws = tmp_ws(mode);
    let input = ws.join("input");
    std::fs::write(&input, [TRUNCATED, suffix].concat()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args([mode, "--workspace"])
        .arg(&ws)
        .current_dir(&ws)
        .env("HOME", &ws)
        .stdin(std::fs::File::open(input).unwrap())
        .output()
        .unwrap();
    std::fs::remove_dir_all(ws).unwrap();
    output
}

fn assert_parse_error(frame: &serde_json::Value) {
    assert_eq!(frame["jsonrpc"], "2.0");
    assert_eq!(frame.get("id"), Some(&serde_json::Value::Null));
    assert_eq!(frame["error"]["code"], -32700);
}

#[test]
fn truncated_utf8_line_does_not_drop_the_next_stdio_request() {
    let output = truncated_request(
        "mcp-server",
        b"\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/list\"}\n",
    );
    assert!(
        output.status.success(),
        "one malformed line must not terminate MCP: {output:?}"
    );
    let frames: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_parse_error(&frames[0]);
    assert_eq!(frames[1]["id"], 7);
    assert!(frames[1]["result"]["tools"].is_array());
}

#[test]
fn truncated_utf8_at_tool_worker_eof_is_a_parse_error() {
    let output = truncated_request("mcp-tool-once", b"");
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected an error frame, not a worker failure: {output:?}"
    );
    assert_parse_error(&serde_json::from_slice(&output.stdout).unwrap());
}

#[test]
fn mcp_server_binary_subcommand_routes_to_stdio_wire_main() {
    // Python console script `team_orchestrator` runs mcp_server.server.main:
    // one JSON-RPC initialize line on stdin yields exactly one JSON-RPC response
    // on stdout. Rust's single binary must expose the equivalent mcp-server
    // subcommand; falling through the ordinary CLI unknown-subcommand path is RED.
    let exe = env!("CARGO_BIN_EXE_team-agent");
    let ws = tmp_ws("initialize");
    let mut child = Command::new(exe)
        .arg("mcp-server")
        .arg("--workspace")
        .arg(&ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn team-agent mcp-server");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"X"}}}}"#
        )
        .unwrap();
    }
    let output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "mcp-server must exit cleanly on EOF; status={:?}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "one initialize request writes one frame: {stdout}"
    );
    let frame: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(frame["jsonrpc"], serde_json::json!("2.0"));
    assert_eq!(frame["id"], serde_json::json!(1));
    assert_eq!(frame["result"]["protocolVersion"], serde_json::json!("X"));
    assert_eq!(
        frame["result"]["serverInfo"]["name"],
        serde_json::json!("team_orchestrator")
    );
    assert_eq!(
        frame["result"]["capabilities"],
        serde_json::json!({"tools": {}})
    );
    let _ = std::fs::remove_dir_all(&ws);
}
