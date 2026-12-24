//! A held read is a text channel. Nothing on this wire can select a local
//! endpoint, address, task, binary, or delivery mode.
use crate::inbox_store;
use crate::messaging::presentation::{
    normalize_report_presentation, normalize_send_presentation, PresentationRequest,
};
use crate::station::send::{self, Authority};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::Path};

pub(super) fn position(value: &str) -> bool {
    value != "end" && inbox_store::valid_cursor(value)
}

pub(super) fn digest(fields: &[&str]) -> String {
    let mut hash = Sha256::new();
    for field in fields {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn member(sender: &str) -> bool {
    !matches!(sender, "" | "." | ".." | "leader" | "operator")
        && !sender.starts_with('-')
        && sender.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Only the original segmented record carries the station's attribution.
/// Do not infer it from the message, the result envelope or today's roster.
pub(super) fn project(record: &Value, workspace: &Path, team: &str) -> Option<Value> {
    let source = &record["provenance"];
    let sender = record["sender"].as_str()?;
    let origin = Path::new(record["origin_workspace"].as_str()?);
    if source["authority"] != "seat"
        || source["sender"] != sender
        || !member(sender)
        || source["team"] != team
        || record["team"] != team
        || record["recipient"] != "leader"
        || record["origin_team"] != team
        || !origin.is_absolute()
        || origin != workspace && origin.canonicalize().ok().as_deref() != Some(workspace)
    {
        return None;
    }
    let mut row = json!({});
    for key in ["cursor", "message_id", "sender", "kind", "content", "envelope", "presentation"] {
        row[key] = record[key].clone();
    }
    Some(row)
}

fn visible(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            '\0'..='\x1f' => char::from_u32(0x2400 + c as u32).unwrap_or('�'),
            '\x7f' => '␡',
            '\u{80}'..='\u{9f}' => '�',
            _ => c,
        })
        .collect()
}

fn clean(value: &mut Value) {
    match value {
        Value::String(s) => *s = visible(s),
        Value::Array(items) => items.iter_mut().for_each(clean),
        Value::Object(fields) => {
            for (key, mut v) in std::mem::take(fields) {
                clean(&mut v);
                fields.insert(visible(&key), v);
            }
        }
        _ => (),
    }
}

#[derive(Deserialize)]
pub(super) struct Page {
    ok: bool,
    team: String,
    pub cursor: String,
    pub active: bool,
    pub messages: Vec<Message>,
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub cursor: String,
    message_id: String,
    sender: String,
    kind: String,
    content: String,
    envelope: Value,
    presentation: Option<PresentationRequest>,
}

pub(super) enum Problem {
    Invalid,
    Lost,
    Taken,
    Offline,
}

impl Page {
    pub fn parse(
        output: super::client::Output,
        team: &str,
        after: &str,
        limit: usize,
    ) -> Result<Self, Problem> {
        let bad = || Problem::Invalid;
        let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| bad())?;
        if value["ok"] == false {
            return Err(match value["reason"].as_str() {
                Some("return_not_held") => Problem::Taken,
                Some("cursor_not_found") => Problem::Lost,
                _ if value["error"].as_str().is_some_and(|s| s.contains("cursor_not_found:")) => {
                    Problem::Lost
                }
                _ => bad(),
            });
        }
        let mut page: Self = serde_json::from_value(value).map_err(|_| bad())?;
        if output.code != super::ExitCode::Ok
            || !page.ok
            || page.team != team
            || page.messages.len() > limit
            || !position(&page.cursor)
            || page.cursor == "0" && after != "0"
        {
            return Err(bad());
        }
        // ic1 positions are opaque, not counters. The page may advance beyond
        // its last visible item because other records were filtered out.
        let mut seen = HashSet::from([after]);
        let last = page.messages.len();
        for (i, row) in page.messages.iter_mut().enumerate() {
            if !member(&row.sender)
                || row.message_id.is_empty()
                || !position(&row.cursor)
                || row.cursor == "0"
                || !seen.insert(&row.cursor)
                || page.cursor == after
                || row.cursor == page.cursor && i + 1 != last
            {
                return Err(bad());
            }
            let mut presentation = row.presentation.take().unwrap_or_default();
            if let Some(id) = &mut presentation.case_id {
                *id = visible(id);
            }
            let wire = json!(presentation);
            match row.kind.as_str() {
                "message" if row.envelope.is_null() => {
                    normalize_send_presentation(None, Some(&wire)).map_err(|_| bad())?;
                }
                "result" if row.envelope.is_object() => {
                    if normalize_report_presentation(Some(&wire)).1.is_some() {
                        return Err(bad());
                    }
                    clean(&mut row.envelope);
                    // A remote station reference is not a local dedupe token.
                    if let Some(payload) = row.envelope.as_object_mut() {
                        payload.remove("dedupe_key");
                        payload.remove("record_ref");
                    }
                }
                _ => return Err(bad()),
            }
            row.presentation = Some(presentation);
            row.content = visible(&row.content);
        }
        Ok(page)
    }
}

impl Message {
    pub fn deliver(mut self, local: &Path, team: &str, node: &str, id: &str) -> bool {
        let sender = format!("{} on node {node}", self.sender);
        if !self.envelope.is_null() {
            self.envelope["node_return"] = json!(id);
        }
        send::execute(
            send::Request {
                workspace: local,
                team: Some(team),
                to: "leader",
                content: &self.content,
                task_id: None,
                message_id: Some(id),
                presentation: &self.presentation.unwrap_or_default(),
                mailbox: false,
                envelope: (!self.envelope.is_null()).then_some(&self.envelope),
            },
            Authority::Operator { sender: &sender },
        )
        .is_ok_and(|v| v["stored"] == true)
    }
}

pub(super) fn notify(local: &Path, team: &str, node: &str, text: &str) {
    let _ = send::execute(
        send::Request {
            workspace: local,
            team: Some(team),
            to: "leader",
            content: text,
            task_id: None,
            message_id: None,
            presentation: &PresentationRequest::default(),
            mailbox: false,
            envelope: None,
        },
        Authority::Operator { sender: &format!("node {node}") },
    );
}

pub(super) fn stored(local: &Path, team: &str, id: &str) -> Result<bool, String> {
    let mut cursor = "0".to_string();
    loop {
        let page = inbox_store::read_after(local, "leader", 64, Some(team), &cursor, None)?;
        let rows = page["messages"].as_array().ok_or("missing inbox records")?;
        if rows.iter().any(|m| m["message_id"] == id) {
            return Ok(true);
        }
        if rows.len() < 64 {
            return Ok(false);
        }
        cursor = page["cursor"].as_str().ok_or("missing inbox cursor")?.into();
    }
}
