use super::{identity::Target, Result, FAILED};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub(crate) const MAX: usize = 16 * 1024 * 1024;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader_team: Option<String>,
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
}

pub(crate) fn read(reader: &mut impl BufRead, limit: usize) -> Result<Value> {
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

pub(crate) fn send(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    writer
        .write_all(&frame(value)?)
        .and_then(|()| writer.flush())
        .map_err(|_| FAILED.into())
}
