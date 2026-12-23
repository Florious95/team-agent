//! Reports a seat files through the public JSON-RPC router, and what they reveal about its open tasks.
//! Shared by the send_task_* contracts. Written from the frozen contract, not from the implementation.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use team_agent::mcp_server::{handle_mcp, TeamOrchestratorTools};
use team_agent::model::ids::{AgentId, TeamKey};

pub struct Call {
    pub refused: bool,
    pub body: Value,
}

impl Call {
    pub fn message(&self) -> &str {
        self.body["message"].as_str().unwrap_or_default()
    }

    /// The one shape every new refusal has.
    pub fn assert_refused(&self, message: &str) {
        self.assert_refused_shape();
        assert_eq!(self.message(), message, "{}", self.body);
    }

    pub fn assert_refused_shape(&self) {
        assert!(self.refused, "must be refused: {}", self.body);
        assert_eq!(self.body["ok"], json!(false), "{}", self.body);
        assert_eq!(
            self.body["reason"],
            json!("invalid_tool_arguments"),
            "{}",
            self.body
        );
        assert_eq!(self.body["exc_type"], json!("ValueError"), "{}", self.body);
        assert!(
            self.body.get("message_id").is_none(),
            "a refusal names no record: {}",
            self.body
        );
    }

    /// The receipt of an accepted report filed under task.
    pub fn assert_filed(&self, task: &str) -> String {
        assert!(!self.refused, "must be accepted under {task}: {}", self.body);
        assert_eq!(self.body["ok"], json!(true), "{}", self.body);
        assert_eq!(self.body["task_id"], json!(task), "{}", self.body);
        self.body["message_id"]
            .as_str()
            .expect("a receipt names its record")
            .to_owned()
    }
}

/// tools/call report_result as seat; arguments are passed exactly as given.
pub fn call(workspace: &Path, team: &str, seat: &str, arguments: Value) -> Call {
    let tools =
        TeamOrchestratorTools::with_identity(workspace, Some(AgentId::new(seat)), Some(TeamKey::new(team)));
    let response = handle_mcp(
        &tools,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "report_result", "arguments": arguments}}),
    )
    .unwrap()
    .expect("tools/call yields a frame");
    let result = response
        .result
        .expect("a refusal is a tool result, not a protocol error");
    Call {
        refused: result["isError"] == json!(true),
        body: serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
    }
}

const PROBE: &str = "probe-";

/// The open tasks as the seat is told of them: (id, excerpt), oldest first. An id that is never open
/// is refused with the list while anything is open; with nothing open it is stored, out of sight of
/// the leader and of results().
pub fn open(workspace: &Path, team: &str, seat: &str) -> Vec<(String, String)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = format!("{PROBE}{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let probe = call(
        workspace,
        team,
        seat,
        json!({"task_id": id, "status": PROBE, "summary": id,
            "presentation": {"sink": "casefile", "class": "progress"}}),
    );
    if !probe.refused {
        return Vec::new();
    }
    probe.assert_refused_shape();
    let prefix = format!("report_result task_id {} is not open; open tasks: ", json!(id));
    let list = probe.message().strip_prefix(&prefix);
    parse_open(list.unwrap_or_else(|| panic!("the refusal lists the open tasks: {}", probe.body)))
}

pub fn open_ids(workspace: &Path, team: &str, seat: &str) -> Vec<String> {
    open(workspace, team, seat)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// "id" ("excerpt"), "id" ("excerpt"): both are JSON strings, so no content can fake a separator.
pub fn parse_open(mut text: &str) -> Vec<(String, String)> {
    fn string(text: &str) -> (String, &str) {
        let mut stream = serde_json::Deserializer::from_str(text).into_iter::<String>();
        let value = stream
            .next()
            .and_then(Result::ok)
            .unwrap_or_else(|| panic!("a JSON string is expected at: {text}"));
        (value, &text[stream.byte_offset()..])
    }
    let mut tasks = Vec::new();
    loop {
        let (id, rest) = string(text);
        let rest = rest
            .strip_prefix(" (")
            .unwrap_or_else(|| panic!("excerpt expected at: {rest}"));
        let (excerpt, rest) = string(rest);
        let rest = rest
            .strip_prefix(')')
            .unwrap_or_else(|| panic!("')' expected at: {rest}"));
        tasks.push((id, excerpt));
        if rest.is_empty() {
            return tasks;
        }
        text = rest
            .strip_prefix(", ")
            .unwrap_or_else(|| panic!("', ' expected at: {rest}"));
    }
}

/// Results in the team's leader inbox, oldest first, without the probes of open().
pub fn results(workspace: &Path, team: &str) -> Vec<Value> {
    if !workspace.join(".team/inbox").exists() {
        return Vec::new();
    }
    team_agent::inbox_store::read(workspace, "leader", 1_000, Some(team)).unwrap()["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|record| record["kind"] == "result")
        .filter(|record| !record["content"].as_str().unwrap_or_default().starts_with(PROBE))
        .collect()
}

/// The seat's durable task record (contract note, "current state" section).
pub fn context_path(workspace: &Path, team: &str, seat: &str) -> PathBuf {
    workspace
        .join(".team/inbox")
        .join(team)
        .join(format!("{seat}.context.json"))
}

/// While held, nothing can be created, replaced or removed directly in directory; its existing
/// subdirectories (the inboxes) stay writable.
#[cfg(unix)]
pub struct ReadOnly(PathBuf);

#[cfg(unix)]
impl ReadOnly {
    pub fn hold(directory: PathBuf) -> Self {
        set_mode(&directory, 0o555);
        let guard = Self(directory);
        assert!(
            std::fs::write(guard.0.join("root-check"), b"").is_err(),
            "FIXTURE: these tests need a user bound by file permissions (not root)"
        );
        guard
    }
}

#[cfg(unix)]
impl Drop for ReadOnly {
    fn drop(&mut self) {
        set_mode(&self.0, 0o700);
    }
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}
