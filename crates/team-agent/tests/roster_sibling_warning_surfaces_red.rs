//! The same-roster warning reaches the doctor and the team status tool, and the Team tools name
//! their team. Doctor JSON carries `sibling_warning` exactly as status gives it, without changing
//! `ok`, `links` or the exit code; `get_team_status` adds `team_key` and `sibling_warning`; when the
//! tool server knows its owning team, each of the three descriptions is its library text followed by
//! ` Team Agent team: <key>.`, and the library list without a team stays bare.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const SID: &str = "11111111-2222-4333-8444-555555555555";

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl Workspace {
    /// `current` (roster `.team/current`, alpha captured) and `research` (the same folder through
    /// the symlink `.team/cur-link`, alpha uncaptured), plus `other` alone on `.team/other`.
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!(
            "ta-roster-warn-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(raw.join(".team/runtime")).unwrap();
        let root = raw.canonicalize().unwrap();
        for folder in ["current", "other"] {
            std::fs::create_dir_all(root.join(".team").join(folder).join("agents")).unwrap();
            std::fs::write(root.join(".team").join(folder).join("TEAM.md"), format!("---\nname: {folder}\n---\nTeam.\n")).unwrap();
        }
        std::os::unix::fs::symlink("current", root.join(".team/cur-link")).unwrap();
        let team = |key: &str, dir: &str, agent: Value| {
            json!({"team_key": key, "team_id": key, "team_dir": root.join(dir), "workspace": root, "status": "stopped",
                   "session_name": format!("team-x-{key}"), "agents": {"alpha": agent}})
        };
        let state = json!({
            "active_team_key": "current",
            "teams": {
                "current": team("current", ".team/current",
                    json!({"owner_team_id": "current", "status": "running", "provider": "claude", "session_id": SID})),
                "research": team("research", ".team/cur-link",
                    json!({"owner_team_id": "research", "status": "running", "provider": "claude"})),
                "other": team("other", ".team/other",
                    json!({"owner_team_id": "other", "status": "running", "provider": "claude"}))
            }
        });
        std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        Self(root)
    }
    fn expected_warning(&self) -> Value {
        let roster = self.0.join(".team/current").to_string_lossy().into_owned();
        json!({
            "message": format!("this workspace also has team current with captured seats alpha on the same roster folder {roster}; this answer is about team research"),
            "teams": [{"team": "current", "roster": roster, "owner": "none", "seats": [{"agent": "alpha", "session_id": SID}]}]
        })
    }
    fn command(&self) -> Command {
        // Hermetic: nothing is inherited but the toolchain basics; HOME and cwd are the workspace.
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear();
        for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.env("HOME", &self.0).current_dir(&self.0);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).arg("--workspace").arg(&self.0).output().unwrap()
    }
    /// One JSON-RPC request to `team-agent mcp-server` as seat alpha of `team`; returns the `result`.
    fn mcp(&self, team: &str, method: &str, params: Value) -> Value {
        let mut child = self
            .command()
            .env("TEAM_AGENT_ID", "alpha")
            .env("TEAM_AGENT_OWNER_TEAM_ID", team)
            .env("TEAM_AGENT_WORKSPACE", &self.0)
            .args(["mcp-server", "--workspace"])
            .arg(&self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let frame: Value = serde_json::from_str(stdout.lines().next().unwrap_or_else(|| {
            panic!("one response frame; stderr={}", String::from_utf8_lossy(&output.stderr))
        }))
        .unwrap();
        frame["result"].clone()
    }
    fn team_status(&self, team: &str) -> Value {
        let result = self.mcp(team, "tools/call", json!({"name": "get_team_status", "arguments": {}}));
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or_else(|| panic!("tool text: {result}"))).unwrap()
    }
}

#[test]
fn r_doctor_json_carries_the_sibling_warning() {
    let ws = Workspace::new("doctor");
    let output = ws.run(&["doctor", "--team", "research", "--json"]);
    let doctor: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("doctor JSON: {error}: {}", String::from_utf8_lossy(&output.stdout)));
    assert_eq!(doctor["schema"], json!("team-agent.doctor.v1"), "{doctor}");
    assert_eq!(doctor["sibling_warning"], ws.expected_warning(), "doctor carries the status value for team research: {doctor}");
}

#[test]
fn r_doctor_without_a_qualifying_sibling_has_a_null_warning() {
    let ws = Workspace::new("doctor-null");
    let output = ws.run(&["doctor", "--team", "other", "--json"]);
    let doctor: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(doctor.get("sibling_warning").is_some_and(Value::is_null), "the key is present and null: {doctor}");
}

#[test]
fn r_doctor_human_output_prints_the_warning_line() {
    let ws = Workspace::new("doctor-human");
    let output = ws.run(&["doctor", "--team", "research"]);
    let text = String::from_utf8_lossy(&output.stdout);
    let expected = format!("warning: {}", ws.expected_warning()["message"].as_str().unwrap());
    assert!(text.lines().any(|line| line.trim() == expected), "doctor prints `{expected}` in full:\n{text}");
}

#[test]
fn g_doctor_warning_never_changes_ok_or_the_exit_code() {
    let with_sibling = Workspace::new("doctor-ok-a");
    let alone = Workspace::new("doctor-ok-b");
    let a = with_sibling.run(&["doctor", "--team", "research", "--json"]);
    let b = alone.run(&["doctor", "--team", "other", "--json"]);
    let (da, db): (Value, Value) = (serde_json::from_slice(&a.stdout).unwrap(), serde_json::from_slice(&b.stdout).unwrap());
    assert_eq!((a.status.code(), da["ok"].clone()), (b.status.code(), db["ok"].clone()), "{da}\n{db}");
}

#[test]
fn r_team_status_tool_names_its_team_key_and_the_warning() {
    let ws = Workspace::new("tool-status");
    let answer = ws.team_status("research");
    assert_eq!(answer["team_key"], json!("research"), "get_team_status names the caller's team: {answer}");
    assert_eq!(answer["sibling_warning"], ws.expected_warning(), "only keys, roster, agent ids and session ids: {answer}");
}

#[test]
fn r_team_status_tool_without_a_sibling_has_a_null_warning() {
    let ws = Workspace::new("tool-null");
    let answer = ws.team_status("other");
    assert_eq!(
        (answer.get("team_key").cloned(), answer.get("sibling_warning").cloned()),
        (Some(json!("other")), Some(Value::Null)),
        "{answer}"
    );
}

#[test]
fn g_team_status_tool_keeps_its_existing_answer() {
    let ws = Workspace::new("tool-keys");
    let answer = ws.team_status("research");
    assert_eq!(answer["ok"], json!(true), "{answer}");
    assert!(answer["agents"].is_array() || answer["agents"].is_object(), "{answer}");
}

#[test]
fn r_tool_descriptions_name_the_owning_team() {
    let ws = Workspace::new("descriptions");
    let listed = ws.mcp("research", "tools/list", json!({}))["tools"].clone();
    let library = team_agent::mcp_server::wire::tools_contract();
    assert_eq!(listed.as_array().map(Vec::len), Some(3), "{listed}");
    for (tool, bare) in listed.as_array().unwrap().iter().zip(&library) {
        assert_eq!(tool["name"], bare["name"], "{listed}");
        assert_eq!(
            tool["description"],
            json!(format!("{} Team Agent team: research.", bare["description"].as_str().unwrap())),
            "the description is the library text, one space, then the team: {tool}"
        );
        assert_eq!(tool["inputSchema"], bare["inputSchema"], "the schema is unchanged: {tool}");
    }
}

#[test]
fn g_library_tool_list_without_a_team_stays_bare() {
    for tool in team_agent::mcp_server::wire::tools_contract() {
        let description = tool["description"].as_str().unwrap();
        assert!(!description.contains("Team Agent team:"), "the library list never names a team: {description}");
    }
}

#[test]
fn g_one_team_lists_byte_identical_tools_for_every_seat() {
    let ws = Workspace::new("identical");
    let first = ws.mcp("research", "tools/list", json!({}));
    let again = ws.mcp("research", "tools/list", json!({}));
    assert_eq!(first.to_string(), again.to_string(), "the list is stable across server starts");
}
