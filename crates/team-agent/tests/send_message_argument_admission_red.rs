//! `send_message` admits its arguments before any addressing or storing: a missing, non-string or
//! blank `content` and any undeclared key are refused as `invalid_tool_arguments`, and nothing is
//! stored. Identity and scope keys keep their own refusals; the deprecated `presentation` input and
//! the declared `to`/`content`/`mailbox` keep working. Driven through the shipped
//! `team-agent mcp-server` over stdio; every send here uses the mailbox path, from an owned worker terminal.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Root(PathBuf);
impl Root {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ta-send-args-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(path.join(".team/runtime")).unwrap();
        let team = json!({
            "team_key": "alpha", "team_id": "alpha",
            "agents": {
                "worker-a": {"owner_team_id": "alpha", "status": "running"},
                "peer-c": {"owner_team_id": "alpha", "status": "running"}
            }
        });
        std::fs::write(
            path.join(".team/runtime/state.json"),
            serde_json::to_vec(&json!({"active_team_key": "alpha", "teams": {"alpha": team}})).unwrap(),
        )
        .unwrap();
        Self(path)
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn command(workspace: &Path) -> Command {
    // Hermetic: nothing is inherited but the toolchain basics; HOME and cwd are the workspace.
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    command.env_clear();
    for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("HOME", workspace).current_dir(workspace);
    command
}

/// One `tools/call send_message` frame; returns (the JSON-RPC `result`, the decoded tool body).
#[path = "support/hermetic.rs"]
mod hermetic;

fn call(workspace: &Path, arguments: Value) -> (Value, Value) {
    let terminal = hermetic::HermeticTestEnv::for_subprocess_with_leader("send-args");
    let path = workspace.join(".team/runtime/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    terminal.bind_worker(&mut state["teams"]["alpha"]["agents"]["worker-a"]);
    std::fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    let mut child = terminal
        .worker_command(env!("CARGO_BIN_EXE_team-agent"), workspace)
        .args(["mcp-server", "--workspace"])
        .arg(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "send_message", "arguments": arguments}})
    )
    .unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "mcp-server exit: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let frame: Value = serde_json::from_str(stdout.lines().next().expect("one response frame")).unwrap();
    let result = frame["result"].clone();
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().expect("tool text body")).unwrap();
    (result, body)
}

fn inbox(workspace: &Path, recipient: &str) -> Vec<Value> {
    let output = command(workspace)
        .args(["inbox", recipient, "-n", "50", "--workspace"])
        .arg(workspace)
        .args(["--team", "alpha", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "inbox: {}", String::from_utf8_lossy(&output.stderr));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    value["messages"].as_array().cloned().unwrap_or_default()
}

fn assert_invalid_arguments(arguments: Value, message: &str) {
    let root = Root::new("refused");
    let (result, body) = call(&root.0, arguments.clone());
    assert_eq!(
        (result["isError"].clone(), body["reason"].clone(), body["error_code"].clone()),
        (json!(true), json!("invalid_tool_arguments"), json!("invalid_tool_arguments")),
        "send_message argument admission: {arguments} must be a tool error with reason and error_code \
         invalid_tool_arguments; got result={result}"
    );
    let text = body["message"].as_str().unwrap_or_default();
    assert!(text.contains(message), "the refusal message must say `{message}`; got {body}");
    assert_eq!(
        inbox(&root.0, "peer-c"),
        Vec::<Value>::new(),
        "a refused send_message stores nothing for any target"
    );
}

#[test]
fn r_missing_content_is_refused_before_anything_is_stored() {
    assert_invalid_arguments(json!({"to": "peer-c", "mailbox": true}), "send_message requires a non-empty string content");
}

#[test]
fn r_whitespace_only_content_is_refused_before_anything_is_stored() {
    assert_invalid_arguments(
        json!({"to": "peer-c", "content": "  \n\t ", "mailbox": true}),
        "send_message requires a non-empty string content",
    );
}

#[test]
fn r_non_string_content_is_refused_before_anything_is_stored() {
    assert_invalid_arguments(json!({"to": "peer-c", "content": 42, "mailbox": true}), "send_message requires a non-empty string content");
}

#[test]
fn r_undeclared_argument_message_without_content_is_refused() {
    // The field incident: a client that never loaded the deferred schema sent `message`, not `content`.
    let root = Root::new("message-key");
    let (result, body) = call(&root.0, json!({"to": "peer-c", "message": "three lines of work", "mailbox": true}));
    assert_eq!(result["isError"], json!(true), "the call must be a tool error; got {result}");
    assert_eq!(body["reason"], json!("invalid_tool_arguments"), "got {body}");
    assert_eq!(inbox(&root.0, "peer-c"), Vec::<Value>::new(), "no empty message may be stored");
}

#[test]
fn r_undeclared_arguments_are_named_in_sorted_order() {
    assert_invalid_arguments(
        json!({"to": "peer-c", "content": "hello", "mailbox": true, "zeta": 1, "message": "dup"}),
        "send_message got undeclared argument(s): message, zeta",
    );
}

#[test]
fn role_controls_never_become_send_message_arguments() {
    for key in ["prompt", "role"] {
        assert_invalid_arguments(
            json!({"to":"peer-c", "content":"task", "mailbox":true, (key):"reviewer"}),
            &format!("send_message got undeclared argument(s): {key}"),
        );
    }
}

#[test]
fn g_declared_arguments_still_store_one_message() {
    let root = Root::new("declared");
    let (result, body) = call(&root.0, json!({"to": "peer-c", "content": "hello peer", "mailbox": true}));
    assert_eq!(result["isError"], json!(false), "a well-formed send must succeed; got {result}");
    assert_eq!(body["status"], json!("stored"), "got {body}");
    let messages = inbox(&root.0, "peer-c");
    assert_eq!(messages.len(), 1, "exactly one stored record: {messages:?}");
    assert!(messages[0].to_string().contains("hello peer"), "the stored record keeps the content: {messages:?}");
}

#[test]
fn g_identity_and_deprecated_presentation_keys_are_not_undeclared() {
    let root = Root::new("known-keys");
    let (result, body) = call(
        &root.0,
        json!({"to": "peer-c", "content": "progress note", "agent_id": "worker-a",
               "presentation": {"sink": "leader", "class": "progress"}}),
    );
    assert_ne!(body["reason"], json!("invalid_tool_arguments"), "agent_id and presentation are known keys; got {result}");
    assert_eq!(inbox(&root.0, "peer-c").len(), 1, "the send is stored: {body}");
}

#[test]
fn g_scope_key_keeps_its_scope_refusal() {
    let root = Root::new("scope-key");
    let (result, body) = call(&root.0, json!({"to": "peer-c", "content": "x", "mailbox": true, "workspace": "/elsewhere"}));
    assert_eq!(result["isError"], json!(true), "got {result}");
    assert_eq!(body["reason"], json!("mcp.scope_refused"), "scope keys keep their own refusal, before argument admission; got {body}");
}
