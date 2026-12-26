//! Pi native adapter. Keep the M36 API and attach stream unchanged.
pub use crate::structured::{
    attach, connect, prepare, probe, run, Client, Marker, Prepared, Probe,
};
pub(crate) use crate::structured::{nonce, row, Result};
use crate::structured::{queue::Pipe, FAILED, INVALID};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

impl Probe {
    pub(crate) fn decode(data: &Value, pi_pid: u32) -> Result<Self> {
        let model = &data["model"];
        let model = model["provider"]
            .as_str()
            .zip(model["id"].as_str())
            .map(|(provider, id)| format!("{provider}/{id}"));
        Ok(Self {
            session_id: data["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(INVALID)?
                .into(),
            session_file: data["sessionFile"].as_str().map(PathBuf::from),
            cwd: std::env::current_dir().map_err(|_| INVALID)?,
            model,
            is_streaming: data["isStreaming"].as_bool().ok_or(INVALID)?,
            is_compacting: data["isCompacting"].as_bool().ok_or(INVALID)?,
            pending_message_count: data["pendingMessageCount"].as_u64().ok_or(INVALID)?,
            pi_pid,
            relay_pid: std::process::id(),
        })
    }
}

pub(crate) fn read_state(
    pipe: &Pipe,
    pid: u32,
    agent: &str,
    verify: impl FnOnce() -> Result<crate::direct_delivery::Directory>,
) -> Result<Probe> {
    let response = pipe.call(json!({"type":"get_state"}), None)?;
    if response["success"] != true {
        return Err(FAILED.into());
    }
    let data = &response["data"];
    let probe = Probe::decode(data, pid)?;
    let d = verify()?;
    let r = row(&d.state, agent);
    if ["session_id", "expected_session_id", "_pending_session_id"]
        .iter()
        .any(|key| r[key].as_str().is_some_and(|id| id != probe.session_id))
        && agent != "leader"
        || r["rollout_path"]
            .as_str()
            .is_some_and(|p| probe.session_file.as_deref() != Some(Path::new(p)))
        || data["cwd"]
            .as_str()
            .is_some_and(|p| Path::new(p) != probe.cwd)
    {
        pipe.close();
        return Err(INVALID.into());
    }
    Ok(probe)
}

use crate::structured::host::NativeQueue;
use team_agent_contract::structured::{Dialect, Event};

#[derive(Default)]
pub(crate) struct Prompt(Option<String>);

impl Dialect for Prompt {
    fn open(&mut self) -> Vec<Value> {
        vec![]
    }
    fn submit(&mut self, token: &str, text: &str) -> Result<Vec<Value>> {
        self.0 = Some(token.into());
        Ok(vec![follow_up(text)])
    }
    fn idle(&self) -> bool {
        self.0.is_none()
    }
    fn kind(&self, frame: &Value) -> &'static str {
        crate::structured::native_kind(frame)
    }
    fn receive(&mut self, frame: &Value) -> Result<Vec<Event>> {
        let Some(token) = self.0.take() else {
            return Ok(vec![]);
        };
        if frame["success"] == false {
            Ok(vec![Event::Rejected {
                token,
                reason: "rejected".into(),
            }])
        } else {
            self.disposition(frame)?;
            Ok(vec![Event::Accepted { token }])
        }
    }
}

impl NativeQueue for Prompt {
    fn ticket(&self) -> Box<dyn NativeQueue> {
        Box::<Self>::default()
    }
    fn probe(
        &self,
        pipe: &Pipe,
        pid: u32,
        agent: &str,
        verify: &dyn Fn() -> Result<crate::direct_delivery::Directory>,
    ) -> Result<Probe> {
        read_state(pipe, pid, agent, verify)
    }
    fn disposition(&self, reply: &Value) -> Result<String> {
        disposition(reply)
            .map(str::to_owned)
            .ok_or_else(|| "uncertain".into())
    }
    fn discard(&self, pipe: &Pipe) {
        discard(pipe);
    }
}

pub(crate) fn follow_up(text: &str) -> Value {
    json!({"type":"prompt","message":text,"streamingBehavior":"followUp"})
}

pub(crate) fn disposition(response: &Value) -> Option<&str> {
    if response["success"] != true {
        return None;
    }
    response["data"]
        .get("disposition")
        .or_else(|| response.get("disposition"))
        .and_then(Value::as_str)
        .filter(|v| matches!(*v, "started" | "queued"))
}

pub(crate) fn discard(pipe: &Pipe) {
    for command in ["clear_queue", "abort"] {
        let _ = pipe.call(json!({"type":command}), None);
    }
}

/// Only a published direct launch may use the terminal for a declared RPC
/// worker. A missing relay marker is never permission to downgrade.
pub fn selected(row: &Value) -> bool {
    if row.get("provider").is_some_and(|provider| provider != "pi") {
        return false;
    }
    row.get("pi_rpc").is_some()
        || row["pi_rpc_mode"] == true
        || row["provider"] == "pi" && row.get("cli_args").is_some()
            && crate::pi_args::from_row(row)
                .and_then(|args| crate::pi_args::validate(&args))
                .map(|rpc| {
                    rpc && (row["pi_rpc_transport"] != "tmux"
                        || !row["pi_editor_generation"].is_string())
                })
                .unwrap_or(true)
}

pub fn attach_command(workspace: &Path, team: &str, agent: &str) -> String {
    use crate::cli::shell_quote;
    format!(
        "team-agent pi-rpc attach {} --team {} --workspace {}",
        shell_quote(agent),
        shell_quote(team),
        shell_quote(&workspace.to_string_lossy())
    )
}

pub fn command(args: &[String]) -> Result<()> {
    let [op, agent, rest @ ..] = args else {
        return Err("expected pi-rpc attach AGENT --team TEAM".into());
    };
    if op != "attach" || agent.starts_with('-') || rest.len() % 2 != 0 {
        return Err("invalid pi-rpc attach arguments".into());
    }
    let mut workspace = None;
    let mut team = None;
    for pair in rest.as_chunks::<2>().0 {
        match pair[0].as_str() {
            "--team" if team.is_none() => team = Some(pair[1].as_str()),
            "--workspace" if workspace.is_none() => {
                workspace = Some(std::path::PathBuf::from(&pair[1]))
            }
            _ => return Err("invalid pi-rpc attach arguments".into()),
        }
    }
    let workspace = workspace.unwrap_or(std::env::current_dir().map_err(|_| INVALID)?);
    attach(
        &workspace,
        team.ok_or("pi-rpc attach requires --team")?,
        agent,
    )
}
