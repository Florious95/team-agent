use super::{identity::Target, Result, FAILED, INVALID};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub(super) const MAX: usize = 16 * 1024 * 1024;
pub(super) const CONTROL: usize = 512 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub v: u8,
    pub rid: String,
    pub op: String,
    pub target: Target,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Probe {
    pub session_id: String,
    pub session_file: Option<PathBuf>,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub is_streaming: bool,
    pub is_compacting: bool,
    pub pending_message_count: u64,
    pub pi_pid: u32,
    pub relay_pid: u32,
}

impl Probe {
    pub fn idle(&self) -> bool {
        !self.is_streaming && !self.is_compacting && self.pending_message_count == 0
    }

    pub(super) fn decode(data: &Value, pi_pid: u32) -> Result<Self> {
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

pub(super) fn read(reader: &mut impl BufRead, limit: usize) -> Result<Value> {
    let mut bytes = Vec::new();
    loop {
        let buf = reader.fill_buf().map_err(|_| FAILED)?;
        if buf.is_empty() {
            return Err(FAILED.into());
        }
        let end = buf.iter().position(|&b| b == b'\n');
        let n = end.unwrap_or(buf.len());
        if bytes.len() + n > limit {
            return Err("pi_rpc: frame limit exceeded".into());
        }
        bytes.extend_from_slice(&buf[..n]);
        reader.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            break;
        }
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    if bytes.contains(&b'\r') {
        return Err("pi_rpc: invalid frame".into());
    }
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| "pi_rpc: expected JSON object".into())
}

pub(super) fn frame(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| FAILED)?;
    if bytes.len() > MAX {
        return Err("pi_rpc: frame limit exceeded".into());
    }
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn send(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    writer
        .write_all(&frame(value)?)
        .and_then(|()| writer.flush())
        .map_err(|_| FAILED.into())
}
