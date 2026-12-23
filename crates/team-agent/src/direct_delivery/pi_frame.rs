//! One complete, shell-inert LF-terminated RPC prompt. A successful paste
//! is not a receipt: require a matching response or native session entry.
use super::{
    input_lock, native_output, pane_identity,
    pi_pane::{Paste, PiPane},
    stage_raw, tmux, Directory, Endpoint,
};
use crate::inbox_store::{self, StoredRecord};
use serde_json::{json, Value};
use std::fmt::Write;
use std::time::{Duration, Instant};

const UNCERTAIN: &str = "uncertain: Pi RPC prompt unconfirmed; do not replay";
pub(super) const ROUTE: &str = "pi_tmux_rpc";

fn frame(text: &str, id: &str) -> Result<String, String> {
    const TAIL: &str = "\",\"streamingBehavior\":\"followUp\"}\n";
    const LIMIT: usize = 1000 - TAIL.len();
    const NOTICE: &str = r"\u000A\u005Btruncated\u003B full message is stored in inbox\u005D";

    // Only the RPC id carries the inbox reference (digits, hex, ':' and ss1).
    let mut line = format!(r#"{{"id":"{id}","type":"prompt","message":""#);
    let mut cut = line.len();
    if cut + NOTICE.len() > LIMIT {
        return Err("Pi RPC inbox reference too long".into());
    }
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || " ,.:_-".contains(ch) {
            line.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(line, "\\u{unit:04X}").map_err(|e| e.to_string())?;
            }
        }
        // Keep the full budget unless the escaped message actually overflows.
        if line.len() + NOTICE.len() <= LIMIT {
            cut = line.len();
        } else if line.len() > LIMIT {
            line.truncate(cut);
            line.push_str(NOTICE);
            break;
        }
    }
    line.push_str(TAIL);
    Ok(line)
}

fn response(e: &Endpoint, id: &str, deadline: Instant) -> Result<Option<&'static str>, String> {
    let capture = native_output(
        tmux(&e.socket).args(["capture-pane", "-p", "-J", "-S", "-2000", "-t", &e.pane_id]),
        deadline,
    )?;
    if !capture.success {
        return Err(UNCERTAIN.into());
    }
    for line in capture.stdout.lines().rev().filter(|s| s.contains(id)) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["id"] == id && v["type"] == "response" && v["command"] == "prompt" {
            return match (v["success"].as_bool(), v["data"]["disposition"].as_str()) {
                (Some(true), Some("started")) => Ok(Some("started")),
                (Some(true), Some("queued")) => Ok(Some("queued")),
                _ => Err(UNCERTAIN.into()),
            };
        }
    }
    Ok(None)
}

// tmux may have discarded a wrapped response (notably when a killed
// fullscreen editor left wrapping disabled). Check a fresh, complete user
// entry with the exact display copy. Pi doesn't persist the RPC id.
fn recorded(d: &Directory, e: &Endpoint, text: &str, at: i64) -> Option<String> {
    use crate::provider::session::capture::count_recorded_user_turns;
    // Pi timestamps a follow-up when queued, but appends its transcript entry
    // only when it runs. An older queued copy cannot confirm this prompt.
    let count = |row: &Value| {
        count_recorded_user_turns(row, "pi", text, at, 2, |message| {
            message["timestamp"].as_i64().is_none_or(|queued| queued >= at)
        })
    };
    let row = d.recipient(&e.agent).ok()?;
    let expected = row["pi_occupant"]["session"].as_str();
    if let Some(id) = row["session_id"].as_str() {
        match count(row) {
            0 => {}
            1 => return Some(id.to_owned()),
            _ => return None,
        }
    }
    let dir =
        crate::lifecycle::launch::pi_mcp::pi_seat_paths(&d.workspace, d.team.as_deref()?, &e.agent)
            .sessions;
    let since = std::time::UNIX_EPOCH + Duration::from_millis(at.try_into().ok()?);
    let mut matches = std::fs::read_dir(dir)
        .ok()?
        .take(1024)
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "jsonl"
                || !entry.file_type().ok()?.is_file()
                || entry.metadata().ok()?.modified().ok()? < since
            {
                return None;
            }
            let id = crate::provider::session_scan::pi::session_in(&path, &d.workspace)?;
            if expected.is_some_and(|s| s != id) {
                return None;
            }
            let candidate = json!({"session_id":id,"rollout_path":path});
            let n = count(&candidate);
            (n > 0).then_some((id, n))
        });
    // Without a bound transcript the match must also be unique across files.
    let (id, n) = matches.next()?;
    (n == 1 && matches.next().is_none()).then_some(id)
}

pub(super) fn send(
    d: &Directory,
    e: &Endpoint,
    pi: &PiPane,
    stored: &StoredRecord,
    text: &str,
) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let pane = &e.pane_id;
    let identity = pane_identity(&e.socket, pane, deadline)?;
    let _lock = input_lock(&identity, pane, deadline)?;
    let id = format!("ta-{}", stored.reference.token());
    let frame = frame(text, &id)?;
    let root = inbox_store::root(&d.workspace, &e.agent, d.team.as_deref())?;
    let record = inbox_store::referenced(&root, &stored.reference)?;
    if record != stored.record
        || record["recipient"] != e.agent
        || record["team"].as_str() != d.team.as_deref()
        || record["framing"] == "bare"
        || record["sender"] != record["provenance"]["sender"]
    {
        return Err("Pi RPC inbox record changed".into());
    }
    if response(e, &id, deadline)?.is_some() {
        return Err(UNCERTAIN.into());
    }
    let buffer = format!("ta-{}", crate::structured::nonce()?);
    let result = (|| {
        if !stage_raw(&e.socket, &buffer, &frame, "pi") {
            return Err("Pi RPC buffer unavailable".into());
        }
        d.verify_endpoint(&e.agent, e, deadline)?;
        pi.verify_bound(d, e, deadline)?;
        let guard = match &pi.paste {
            Paste::Flag(flag) => format!("#{{==:#{{pid}}:#{{pane_pid}}:#{{pane_dead}}:#{{bracket_paste_flag}}:#{{alternate_on}}:#{{pane_in_mode}},{}:{}:0:{}:{}:0}}",
                pi.server,pi.root,u8::from(*flag),u8::from(pi.alternate)),
            // Require an absent flag, not zero, and the same allowlisted
            // foreground command. A persistent shell keeps its pane PID.
            Paste::LegacyRpc(name) => {
                let guard = format!("#{{==:#{{pid}}:#{{pane_pid}}:#{{pane_dead}}:#{{bracket_paste_flag}}:#{{alternate_on}}:#{{pane_in_mode}}:#{{pane_current_command}},{}:{}:0::{}:0:{name}}}",
                    pi.server,pi.root,u8::from(pi.alternate));
                if matches!(name.as_str(), "sh" | "bash" | "dash") {
                    // The inert tail may have the same shell image and PID.
                    format!("#{{&&:{guard},#{{==:#{{{}}},running}}}}", crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION)
                } else {
                    guard
                }
            }
            _ => return Err("Pi RPC mode unverified".into()),
        };
        let paste = format!("paste-buffer -r -d -b {buffer} -t {pane}");
        let at = chrono::Utc::now().timestamp_millis();
        let out = native_output(
            tmux(&e.socket).args([
                "if-shell",
                "-F",
                "-t",
                pane,
                &guard,
                &paste,
                "display-message -p skipped",
            ]),
            deadline,
        )
        .map_err(|_| UNCERTAIN)?;
        if !out.success {
            return Err(UNCERTAIN.into());
        }
        if out.stdout.trim() == "skipped" {
            return Err("Pi pane changed before paste".into());
        }
        pi.verify_bound(d, e, deadline).map_err(|_| UNCERTAIN)?;
        for ms in [15, 60, 180, 500, 1000] {
            std::thread::sleep(Duration::from_millis(ms));
            let reply = response(e, &id, deadline).map_err(|_| UNCERTAIN)?;
            if reply.is_none() && ms != 1000 {
                continue;
            }
            let row = d.recipient(&e.agent).map_err(|_| UNCERTAIN)?;
            let session = if reply.is_none() || row["pi_occupant"]["session"].is_null() {
                let prompt: Value = serde_json::from_str(&frame).map_err(|_| UNCERTAIN)?;
                recorded(d, e, prompt["message"].as_str().ok_or(UNCERTAIN)?, at)
            } else {
                None
            };
            if let Some(disposition) = reply.or_else(|| session.as_ref().map(|_| "recorded")) {
                pi.verify_bound(d, e, deadline).map_err(|_| UNCERTAIN)?;
                if let Some(session) = session.filter(|_| row["pi_occupant"]["session"].is_null()) {
                    let mut occupant = row["pi_occupant"].clone();
                    occupant["session"] = json!(session);
                    pi.commit(d, e, occupant).map_err(|_| UNCERTAIN)?;
                }
                return Ok(json!({"route":ROUTE, "delivery":"native", "accepted":true,
                    "disposition":disposition,"pane_id":pane,"dialect":"pi"}));
            }
        }
        Err(UNCERTAIN.into())
    })();
    if result.is_err() {
        let _ = tmux(&e.socket)
            .args(["delete-buffer", "-b", &buffer])
            .output();
    }
    result
}
