//! Send refusals carry the right type.
//! - `send_message` value errors (a non-boolean `mailbox`, a rejected deprecated `presentation`
//!   class, `mailbox` together with `presentation`) are argument errors (`invalid_tool_arguments`)
//!   decided before any addressing, with their messages unchanged and nothing stored.
//! - `initialize` names the running binary's own version.
//! - A send whose selected workspace has no `.team`, or whose `.team` has no runtime state, is
//!   refused `workspace_not_found` / `state_not_found` with an action naming `--workspace` and no
//!   raw operating-system error text.
//! - A refusal lists each runtime team key once in `available_team_keys`.
//! - A send to a stopped teammate stays a stored message.
//!   Driven through the shipped `team-agent mcp-server` and `team-agent send`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Root(PathBuf);
impl Root {
    fn dir(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ta-send-classes-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    /// One team `alpha` whose agents are given as (name, status).
    fn team(tag: &str, agents: &[(&str, &str)]) -> Self {
        let root = Self::dir(tag);
        std::fs::create_dir_all(root.0.join(".team/runtime")).unwrap();
        let agents: serde_json::Map<String, Value> = agents
            .iter()
            .map(|(name, status)| (name.to_string(), json!({"owner_team_id": "alpha", "status": status})))
            .collect();
        let team = json!({"team_key": "alpha", "team_id": "alpha", "agents": agents});
        std::fs::write(
            root.0.join(".team/runtime/state.json"),
            serde_json::to_vec(&json!({"active_team_key": "alpha", "teams": {"alpha": team}})).unwrap(),
        )
        .unwrap();
        root
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Hermetic: nothing is inherited but the toolchain basics; HOME and cwd are the root.
fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    command.env_clear();
    for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("HOME", root).current_dir(root);
    command
}

/// The tool server of worker `worker-a` of team `alpha`, fed the given frames; returns each answer.
#[path = "support/hermetic.rs"]
mod hermetic;

fn tool_server(root: &Path, frames: &[Value]) -> Vec<Value> {
    let terminal = hermetic::HermeticTestEnv::for_subprocess_with_leader("send-refusal");
    let path = root.join(".team/runtime/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    terminal.bind_worker(&mut state["teams"]["alpha"]["agents"]["worker-a"]);
    std::fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    let mut child = terminal
        .worker_command(env!("CARGO_BIN_EXE_team-agent"), root)
        .args(["mcp-server", "--workspace"])
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for frame in frames {
        writeln!(input, "{frame}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "mcp-server exit: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn send_message(root: &Path, arguments: Value) -> (Value, Value) {
    let frame = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "send_message", "arguments": arguments}});
    let answer = tool_server(root, &[frame]).remove(0);
    let result = answer["result"].clone();
    let body: Value = serde_json::from_str(result["content"][0]["text"].as_str().expect("tool text body")).unwrap();
    (result, body)
}

fn inbox(root: &Path, recipient: &str) -> Vec<Value> {
    let output = command(root)
        .args(["inbox", recipient, "-n", "50", "--workspace"])
        .arg(root)
        .args(["--team", "alpha", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "inbox: {}", String::from_utf8_lossy(&output.stderr));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    value["messages"].as_array().cloned().unwrap_or_default()
}

fn assert_argument_error(arguments: Value, message: &str) {
    let root = Root::team("args", &[("worker-a", "running"), ("peer-c", "running")]);
    let (result, body) = send_message(&root.0, arguments.clone());
    assert_eq!(
        (result["isError"].clone(), body["reason"].clone(), body["error_code"].clone()),
        (json!(true), json!("invalid_tool_arguments"), json!("invalid_tool_arguments")),
        "a send_message value error is an argument error: {arguments} must answer reason and \
         error_code invalid_tool_arguments; got {body}"
    );
    assert_eq!(body["message"], json!(message), "the refusal message is unchanged: {body}");
    assert_eq!(inbox(&root.0, "peer-c"), Vec::<Value>::new(), "a refused send stores nothing");
}

#[test]
fn r_non_boolean_mailbox_is_an_argument_error() {
    assert_argument_error(json!({"to": "peer-c", "content": "hello", "mailbox": "yes"}), "mailbox_must_be_boolean");
}

#[test]
fn r_rejected_presentation_class_is_an_argument_error() {
    assert_argument_error(
        json!({"to": "peer-c", "content": "hello", "presentation": {"class": "stage_result"}}),
        "deprecated_message_class:stage_result_requires_result_route",
    );
}

#[test]
fn r_mailbox_with_presentation_is_an_argument_error() {
    assert_argument_error(
        json!({"to": "peer-c", "content": "hello", "mailbox": true, "presentation": {"class": "message"}}),
        "mailbox_conflicts_with_deprecated_presentation",
    );
}

#[test]
fn g_boolean_mailbox_still_stores_one_message() {
    let root = Root::team("mailbox", &[("worker-a", "running"), ("peer-c", "running")]);
    let (result, body) = send_message(&root.0, json!({"to": "peer-c", "content": "hello", "mailbox": true}));
    assert_eq!(result["isError"], json!(false), "{body}");
    assert_eq!(inbox(&root.0, "peer-c").len(), 1, "{body}");
}

#[test]
fn r_initialize_names_the_running_binary_version() {
    let root = Root::team("init", &[("worker-a", "running")]);
    let answer = tool_server(
        &root.0,
        &[json!({"jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}})],
    )
    .remove(0);
    assert_eq!(answer["result"]["serverInfo"]["name"], json!("team_orchestrator"), "{answer}");
    assert_eq!(
        answer["result"]["serverInfo"]["version"],
        json!(env!("CARGO_PKG_VERSION")),
        "serverInfo.version is the running binary's own version, never a fixed literal: {answer}"
    );
}

fn cli_send(root: &Path, workspace: &Path, args: &[&str]) -> (Output, Value) {
    let output = command(root).arg("send").args(args).arg("--workspace").arg(workspace).arg("--json").output().unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        json!({"unparsed_stdout": String::from_utf8_lossy(&output.stdout), "stderr": String::from_utf8_lossy(&output.stderr)})
    });
    (output, value)
}

fn assert_typed_workspace_refusal(workspace: &Path, root: &Path, reason: &str) {
    let (output, value) = cli_send(root, workspace, &["c1", "hello"]);
    assert_eq!(output.status.code(), Some(1), "a refusal exits 1: {value}");
    assert_eq!((value["ok"].clone(), value["reason"].clone()), (json!(false), json!(reason)), "typed refusal: {value}");
    assert!(
        value["action"].as_str().is_some_and(|action| action.contains("--workspace")),
        "the action names --workspace: {value}"
    );
    let text = value.to_string();
    assert!(
        !text.contains("os error") && !text.contains("No such file or directory") && !text.contains("internal_runtime_error"),
        "no raw operating-system error text and never internal_runtime_error: {value}"
    );
}

#[test]
fn r_a_selected_workspace_without_team_folder_is_refused_workspace_not_found() {
    let root = Root::dir("no-team");
    let workspace = root.0.join("plain");
    std::fs::create_dir_all(&workspace).unwrap();
    assert_typed_workspace_refusal(&workspace, &root.0, "workspace_not_found");
}

#[test]
fn r_a_team_folder_without_runtime_state_is_refused_state_not_found() {
    let root = Root::dir("no-state");
    let workspace = root.0.join("empty-team");
    std::fs::create_dir_all(workspace.join(".team")).unwrap();
    assert_typed_workspace_refusal(&workspace, &root.0, "state_not_found");
}

#[test]
fn r_a_refusal_lists_each_team_key_once() {
    let root = Root::team("keys", &[("c1", "running"), ("c2", "running")]);
    let (_, value) = cli_send(&root.0, &root.0, &["c9", "hello", "--team", "alpha"]);
    assert_eq!(value["reason"], json!("name_not_resolvable"), "{value}");
    for keys in [&value["available_team_keys"], &value["invalid_details"][0]["available_team_keys"]] {
        assert_eq!(keys, &json!(["alpha"]), "each runtime team key is listed once: {value}");
    }
}

#[test]
fn g_a_send_to_a_stopped_teammate_is_stored_not_refused() {
    let root = Root::team("stopped", &[("c1", "running"), ("c2", "stopped")]);
    let (output, value) = cli_send(&root.0, &root.0, &["c2", "hello", "--team", "alpha"]);
    assert_eq!(output.status.code(), Some(0), "{value}");
    assert_eq!(value["ok"], true);
    assert_eq!(value["status"], "stored");
    assert!(value.get("live").is_none());
    assert!(
        value["delivery_error"].as_str().is_some_and(|error| error.starts_with("recipient_not_running")),
        "stored with the reason nothing was typed: {value}"
    );
    assert!(!value.to_string().contains("name_not_live"), "{value}");
    assert_eq!(inbox(&root.0, "c2").len(), 1, "{value}");
}
