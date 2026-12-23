//! Append-only C3 segments. One recipient lock; no SQL, message index or status table.
use crate::station::codec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

mod cursor;
pub(crate) use cursor::{read_after, valid_cursor};

pub const DEDUPE_WINDOW: usize = 1024;
const SEGMENT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum RecordKind {
    Message,
    ReportResult,
    Unknown(String),
}
impl From<String> for RecordKind {
    fn from(s: String) -> Self {
        match s.as_str() {
            "message" => Self::Message,
            "result" => Self::ReportResult,
            _ => Self::Unknown(s),
        }
    }
}
impl From<RecordKind> for String {
    fn from(s: RecordKind) -> Self {
        match s {
            RecordKind::Message => "message".into(),
            RecordKind::ReportResult => "result".into(),
            RecordKind::Unknown(s) => s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordRef {
    pub segment: u64,
    pub seq: u64,
    pub offset: u64,
    pub length: u64,
    pub checksum: String,
}
impl RecordRef {
    fn from_frame(segment: u64, offset: u64, line: &[u8], value: &Value) -> Self {
        Self {
            segment,
            seq: value["seq"].as_u64().unwrap_or(0),
            offset,
            length: line.len() as u64,
            checksum: value["checksum"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("{:x}", Sha256::digest(line))),
        }
    }

    pub fn token(&self) -> String {
        format!(
            "ss1:{}:{}:{}:{}:{}",
            self.segment, self.seq, self.offset, self.length, self.checksum
        )
    }
    pub(crate) fn submission_path(&self, root: &Path) -> PathBuf {
        root.join(".submission").join(format!("{:x}.json", Sha256::digest(self.token().as_bytes())))
    }
    pub fn parse(token: &str) -> Result<Self, String> {
        let p: Vec<_> = token.split(':').collect();
        if p.len() != 6
            || p[0] != "ss1"
            || p[5].len() != 64
            || !p[5].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid_dedupe_key".into());
        }
        let number = |i: usize| {
            p[i].parse::<u64>()
                .map_err(|_| "invalid_dedupe_key".to_string())
        };
        let value = Self {
            segment: number(1)?,
            seq: number(2)?,
            offset: number(3)?,
            length: number(4)?,
            checksum: p[5].to_string(),
        };
        if value.segment == 0 || value.seq == 0 || value.length == 0 {
            return Err("invalid_dedupe_key".into());
        }
        Ok(value)
    }
}
pub struct StoredRecord {
    pub record: Value,
    pub reference: RecordRef,
    pub duplicate: bool,
}

fn component(s: &str) -> Result<String, String> {
    crate::model::paths::encode_scope_component(s).map_err(|_| "invalid inbox scope component".into())
}
pub(crate) fn root(workspace: &Path, recipient: &str, team: Option<&str>) -> Result<PathBuf, String> {
    let mut root = workspace.join(".team/inbox");
    if let Some(team) = team {
        root.push(component(team)?);
    }
    Ok(root.join(component(recipient)?))
}
pub(crate) fn task_path(
    workspace: &Path,
    recipient: &str,
    team: Option<&str>,
) -> Result<PathBuf, String> {
    Ok(root(workspace, recipient, team)?
        .parent()
        .unwrap()
        .join(format!("{recipient}.context.json")))
}
fn mkdir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let missing: Vec<_> = path
        .ancestors()
        .take_while(|p| !p.exists())
        .map(Path::to_path_buf)
        .collect();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|e| e.to_string())?;
    // A durable segment is insufficient if a newly-created ancestor entry can
    // disappear on reboot. Persist each new directory's link before accepting data.
    #[cfg(unix)]
    for directory in missing.iter().rev() {
        File::open(directory.parent().ok_or("directory has no parent")?)
            .and_then(|parent| parent.sync_all())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn open(path: &Path, create: bool) -> Result<File, String> {
    let mut options = OpenOptions::new();
    // Windows append-only handles cannot truncate an uncommitted suffix.
    options.read(true).write(create).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.append(create).mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map_err(|e| e.to_string())
}
fn segments(root: &Path) -> Result<Vec<(u64, PathBuf)>, String> {
    let entries = match std::fs::read_dir(root) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_file() {
            if let Some(n) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_suffix(".jsonl"))
                .and_then(|s| s.parse::<u64>().ok())
            {
                paths.push((n, entry.path()));
            }
        }
    }
    paths.sort_by_key(|(n, _)| *n);
    Ok(paths)
}
/// Bounded, non-mutating checksum probe of the latest committed segment tail.
/// A non-newline suffix is uncommitted, not silently reported as a valid frame.
pub(crate) fn probe_tail(workspace: &Path, recipient: &str, team: Option<&str>) -> Result<(usize, bool), String> {
    let root = root(workspace, recipient, team)?;
    let lock_path = root.parent().ok_or("inbox_parent_missing")?.join(".locks").join(format!("{}.lock", component(recipient)?));
    let _lock = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(file) => {
            if !crate::platform::file_lock::try_lock_once_nonblocking(&file).map_err(|e| e.to_string())? {
                return Err("inbox_append_busy".into());
            }
            Some(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let segments = segments(&root)?;
    let mut paths: Vec<PathBuf> = segments.last().map(|(_, path)| path.clone()).into_iter().collect();
    paths.push(root.parent().unwrap().join(format!("{}.jsonl", component(recipient)?)));
    paths.push(workspace.join(".team/inbox").join(format!("{recipient}.jsonl")));
    paths.sort(); paths.dedup();
    let mut checked = 0;
    let mut unverified = false;
    for path in paths.into_iter().filter(|p| p.is_file()) {
        let mut file = open(&path, false)?;
        if !crate::platform::file_lock::try_lock_once_nonblocking(&file).map_err(|e| e.to_string())? {
            return Err("inbox_append_busy".into());
        }
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let start = size.saturating_sub(2 * 1024 * 1024);
        file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(2 * 1024 * 1024).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        let begin = if start == 0 { 0 } else { bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |i| i + 1) };
        if size > 0 && begin == bytes.len() { unverified = true; }
        for frame in bytes[begin..].split_inclusive(|b| *b == b'\n') {
            if !frame.ends_with(b"\n") { unverified = true; break; }
            if frame.iter().all(u8::is_ascii_whitespace) { continue; }
            let value = codec::decode(frame).map_err(|e| format!("inbox_frame_invalid:{recipient}: {e}"))?;
            if value["opaque"] == true { unverified = true; continue; }
            if team.is_none_or(|team| value["team"].as_str().is_none_or(|owner| owner == team)) { checked += 1; }
        }
    }
    Ok((checked, unverified))
}

fn segment_path(root: &Path, n: u64) -> PathBuf {
    root.join(format!("{n:08}.jsonl"))
}

/// Reverse bounded scanning: at most one record-sized carry buffer, never a
/// whole history allocation. A non-newline-terminated suffix is not committed.
fn reverse_lines(
    path: &Path,
    mut visit: impl FnMut(u64, &[u8]) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut file = open(path, false)?;
    let mut end = file.metadata().map_err(|e| e.to_string())?.len();
    let mut carry = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(8192);
        let mut bytes = vec![0; (end - start) as usize];
        file.seek(SeekFrom::Start(start))
            .map_err(|e| e.to_string())?;
        file.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(&carry);
        let Some(mut right) = bytes.iter().rposition(|b| *b == b'\n').map(|n| n + 1) else {
            end = start;
            continue;
        };
        loop {
            let left = bytes[..right - 1]
                .iter()
                .rposition(|b| *b == b'\n')
                .map(|n| n + 1);
            match left {
                Some(left) => {
                    if !visit(start + left as u64, &bytes[left..right])? {
                        return Ok(false);
                    }
                    right = left;
                }
                None if start == 0 => {
                    if !visit(0, &bytes[..right])? {
                        return Ok(false);
                    }
                    carry.clear();
                    break;
                }
                None => {
                    carry = bytes[..right].to_vec();
                    break;
                }
            }
        }
        end = start;
    }
    Ok(true)
}
fn scan_recent(
    paths: &[(u64, PathBuf)],
    limit: usize,
    mut visit: impl FnMut(Value, RecordRef) -> Result<bool, String>,
) -> Result<usize, String> {
    let mut seen = 0;
    let mut malformed = 0;
    for (segment, path) in paths.iter().rev() {
        if !reverse_lines(path, |offset, line| {
            if line.iter().all(u8::is_ascii_whitespace) {
                return Ok(true);
            }
            let value = match codec::decode(line) {
                Ok(v) => v,
                Err(_) => {
                    malformed += 1;
                    return Ok(true);
                }
            };
            let reference = RecordRef::from_frame(*segment, offset, line, &value);
            seen += 1;
            Ok(visit(value, reference)? && seen < limit)
        })? {
            break;
        }
    }
    Ok(malformed)
}
/// A result is published to this team's leader inbox, not the worker's inbox.
/// Ordinary replies, including later ones, do not acknowledge a specific task.
pub(crate) fn recipient_result_after(workspace: &Path, team: &str, sender: &str, task: &str,
    submitted_at_ms: i64, deadline: std::time::Instant) -> bool {
    let Some(submitted) = chrono::DateTime::from_timestamp_millis(submitted_at_ms) else { return false };
    let Ok(mut paths) = root(workspace, "leader", Some(team)).and_then(|root| segments(&root)) else { return false };
    // Producers timestamp before acquiring the append lock: frames within a
    // segment need not be in timestamp order. Skip only untouched old segments.
    let since: std::time::SystemTime = submitted.into();
    paths.retain(|(_, p)| !matches!(p.metadata().and_then(|m| m.modified()), Ok(t) if t < since));
    let mut found = false;
    let _ = scan_recent(&paths, usize::MAX, |record, _| {
        let time = record["created_at"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        found = record["kind"] == "result" && record["sender"] == sender && record["recipient"] == "leader"
            && record["team"] == team && record["task_id"] == task && time.is_some_and(|time| time > submitted)
            && record["origin_team"].as_str().is_none_or(|origin| origin == team)
            && record["origin_workspace"].as_str().is_none_or(|origin| Path::new(origin) == workspace);
        Ok(!found && std::time::Instant::now() < deadline)
    });
    found
}

// Retry a closing report without allowing a lookup miss to append a new
// result under a task which may no longer be eligible.
pub(crate) fn recent_report(workspace: &Path, team: &str, sender: &str, request: &str, envelope: &Value)
    -> Result<Option<StoredRecord>, String> {
    let paths = segments(&root(workspace, "leader", Some(team))?)?;
    let mut found = None;
    scan_recent(&paths, DEDUPE_WINDOW, |record, reference| {
        if record["request_id"] == request && record["kind"] == "result" && record["sender"] == sender
            && record["team"] == team && record["recipient"] == "leader"
            && same_request(&json!({"envelope":envelope}), &json!({"envelope":record["envelope"]}))
        {
            found = Some(StoredRecord { record, reference, duplicate: true });
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(found)
}

fn same_request(a: &Value, b: &Value) -> bool {
    let normalize = |v: &Value| {
        let mut v = v.clone();
        if let Some(fields) = v.as_object_mut() {
            for key in [
                "v",
                "requires",
                "message_id",
                "request_id",
                "created_at",
                "seq",
                "checksum",
                "provenance",
                "submission_tracking",
                "dedupe_key",
                "record_ref",
            ] {
                fields.remove(key);
            }
            if fields.get("framing").and_then(Value::as_str) == Some("framed") {
                fields.remove("framing");
            }
            if let Some(envelope) = fields.get_mut("envelope").and_then(Value::as_object_mut) {
                envelope.remove("dedupe_key");
                envelope.remove("record_ref");
            }
        }
        v.sort_all_objects();
        v
    };
    normalize(a) == normalize(b)
}
fn key(record: &Value) -> Option<&str> {
    record
        .get("request_id")
        .or_else(|| record.get("message_id"))
        .and_then(Value::as_str)
}
pub(crate) fn referenced(root: &Path, reference: &RecordRef) -> Result<Value, String> {
    let mut file = open(&segment_path(root, reference.segment), false)
        .map_err(|_| "idempotency_window_expired")?;
    if reference
        .offset
        .checked_add(reference.length)
        .is_none_or(|n| n > file.metadata().map(|m| m.len()).unwrap_or(0))
    {
        return Err("idempotency_window_expired".into());
    }
    file.seek(SeekFrom::Start(reference.offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(reference.length)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let value = codec::decode(&bytes)?;
    if value["seq"].as_u64() != Some(reference.seq)
        || value["checksum"].as_str() != Some(&reference.checksum)
    {
        return Err("dedupe_reference_mismatch".into());
    }
    Ok(value)
}

pub(crate) fn referenced_request(root: &Path, token: &str, record: &Value) -> Result<StoredRecord, String> {
    let reference = RecordRef::parse(token)?;
    let existing = referenced(root, &reference)?;
    if !same_request(&existing, record) {
        return Err("dedupe_key_conflict".into());
    }
    Ok(StoredRecord { record: existing, reference, duplicate: true })
}

/// Under the writer lock, delimit malformed fragments for diagnostics, but
/// never publish a decodable record that was missing its commit marker (LF).
fn prepare_append(file: &mut File) -> std::io::Result<u64> {
    let size = file.seek(SeekFrom::End(0))?;
    let mut end = size;
    let mut buffer = [0; 8192];
    while end > 0 {
        let start = end.saturating_sub(buffer.len() as u64);
        let bytes = &mut buffer[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(bytes)?;
        if let Some(lf) = bytes.iter().rposition(|b| *b == b'\n') {
            end = start + lf as u64 + 1;
            break;
        }
        end = start;
    }
    if end < size {
        file.seek(SeekFrom::Start(end))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        tail.push(b'\n');
        if codec::decode(&tail).is_err() {
            file.write_all(b"\n")?;
            return Ok(size + 1);
        }
        file.set_len(end)?;
        file.seek(SeekFrom::Start(end))?;
    }
    Ok(end)
}

pub fn append(workspace: &Path, recipient: &str, record: &Value) -> Result<(), String> {
    if record.get("v").is_some() {
        return store(workspace, recipient, record).map(|_| ());
    }
    // Explicit unversioned compatibility path; new business ingress always emits v1.
    let root = root(workspace, recipient, record["team"].as_str())?;
    mkdir(root.parent().unwrap())?;
    let mut file = open(
        &root.parent().unwrap().join(format!("{}.jsonl", component(recipient)?)),
        true,
    )?;
    file.lock().map_err(|e| e.to_string())?;
    let mut bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    prepare_append(&mut file).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_data().map_err(|e| e.to_string())
}
pub fn store(workspace: &Path, recipient: &str, record: &Value) -> Result<StoredRecord, String> {
    store_with_window(workspace, recipient, record, DEDUPE_WINDOW)
}
pub(crate) fn store_with_window(workspace: &Path, recipient: &str, record: &Value, window: usize) -> Result<StoredRecord, String> {
    if record.get("v").is_some_and(|v| v.as_u64() != Some(1)) {
        return Err("unsupported_version".into());
    }
    if record.get("v").is_some() {
        codec::authorize_mutation(record, &["station.inbox-commit.v1"])?;
    }
    let root = root(workspace, recipient, record["team"].as_str())?;
    mkdir(&root)?;
    let locks = root.parent().unwrap().join(".locks");
    mkdir(&locks)?;
    let lock = open(&locks.join(format!("{}.lock", component(recipient)?)), true)?;
    lock.lock().map_err(|e| e.to_string())?; // flock on Unix; LockFileEx on Windows
    if let Some(token) = record["dedupe_key"].as_str() {
        return referenced_request(&root, token, record);
    }
    let paths = segments(&root)?;
    let mut last = 0;
    let mut duplicate = None;
    scan_recent(&paths, window, |existing, reference| {
        last = last.max(reference.seq);
        if key(record).is_some() && key(&existing) == key(record) && existing["opaque"] != true {
            if !same_request(&existing, record) {
                return Err("request_id_conflict".into());
            }
            duplicate = Some(StoredRecord {
                record: existing,
                reference,
                duplicate: true,
            });
            return Ok(false);
        }
        Ok(true)
    })?;
    if let Some(record) = duplicate {
        return Ok(record);
    }
    let seq = last.checked_add(1).ok_or("sequence exhausted")?;
    let line = codec::encode(record, seq)?;
    let mut segment = paths.last().map_or(1, |(n, _)| *n);
    let mut file = open(&segment_path(&root, segment), true)?;
    let mut offset = prepare_append(&mut file).map_err(|e| e.to_string())?;
    if offset > 0 && offset.saturating_add(line.len() as u64) > SEGMENT_BYTES {
        segment = segment.checked_add(1).ok_or("segment exhausted")?;
        file = open(&segment_path(&root, segment), true)?;
        offset = 0;
    }
    file.write_all(&line).map_err(|e| e.to_string())?;
    file.sync_data().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    File::open(&root)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())?;
    let record = codec::decode(&line)?;
    let reference = RecordRef {
        segment,
        seq,
        offset,
        length: line.len() as u64,
        checksum: record["checksum"]
            .as_str()
            .ok_or("checksum missing")?
            .into(),
    };
    Ok(StoredRecord {
        record,
        reference,
        duplicate: false,
    })
}

pub fn record(
    sender: &str,
    recipient: &str,
    content: &str,
    team: Option<&str>,
    kind: &str,
) -> Value {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = format!(
        "inbox-{}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    json!({"v":1,"message_id":id,"created_at":chrono::Utc::now().to_rfc3339(),"sender":sender,"recipient":recipient,"content":content,"team":team,"kind":kind})
}
fn selected_team(workspace: &Path, team: Option<&str>) -> Result<Option<String>, String> {
    Ok(match team {
        Some(team) => Some(team.to_string()),
        None => match crate::direct_delivery::directory_with_reason(workspace, None) {
            Ok(directory) => directory.team,
            Err(error) if error.code == "name_ambiguous" => return Err(error.message),
            // Legacy inboxes can exist without a runtime-state directory.
            Err(_) => None,
        },
    })
}

/// No acknowledgment, repair, migration, or filesystem creation on read.
pub fn read(
    workspace: &Path,
    recipient: &str,
    limit: usize,
    team: Option<&str>,
) -> Result<Value, String> {
    let selected = selected_team(workspace, team)?;
    let root = root(workspace, recipient, selected.as_deref())?;
    let paths = segments(&root)?;
    let scoped_legacy = root.parent().unwrap().join(format!("{}.jsonl", component(recipient)?));
    let global_legacy = workspace.join(".team/inbox").join(format!("{recipient}.jsonl"));
    let mut messages = VecDeque::new();
    let mut malformed = if limit == 0 {
        0
    } else {
        scan_recent(&paths, limit, |mut value, reference| {
            if value["opaque"] == true
                || selected
                    .as_deref()
                    .is_none_or(|team| value["team"].as_str() == Some(team))
            {
                if value["submission_tracking"] == 1 {
                    crate::station::send::project_submission_rescue(&reference.submission_path(&root), &mut value)?;
                }
                messages.push_front(value);
            }
            Ok(true)
        })?
    };
    let mut previous = None;
    for value in &messages {
        if value["opaque"] == true {
            previous = None;
            continue;
        }
        if let Some(seq) = value["seq"].as_u64() {
            if previous.is_some_and(|prev| seq != prev + 1) {
                return Err(format!(
                    "seq_gap: expected {}, found {seq}",
                    previous.unwrap() + 1
                ));
            }
            previous = Some(seq);
        }
    }
    // Old helpers can keep writing either flat file after the new segments exist.
    // Filter before limiting each legacy stream; never assign unscoped rows in a
    // multi-team workspace merely because the caller selected one team.
    let single_team = crate::direct_delivery::snapshot(workspace).ok().is_some_and(|state| {
        let matches = |key: &str, team: &Value| selected.as_deref().is_none_or(|selected|
            crate::state::projection::team_selector_matches(selected, key, team));
        match state.get("teams").and_then(Value::as_object).filter(|teams| !teams.is_empty()) {
            Some(teams) => teams.len() == 1 && teams.iter().any(|(key, team)| matches(key, team)),
            None => ["team_key", "active_team_key", "team_id"].iter()
                .filter_map(|key| state.get(key).and_then(Value::as_str))
                .any(|key| !key.is_empty() && matches(key, &state)),
        }
    });
    let mut legacy_paths = vec![scoped_legacy];
    if legacy_paths[0] != global_legacy { legacy_paths.push(global_legacy); }
    let mut unattributed = 0;
    let mut merged_legacy = false;
    for path in legacy_paths.into_iter().filter(|path| path.is_file()) {
        if limit == 0 { break; }
        let mut tail = VecDeque::new();
        malformed += scan_recent(&[(0, path)], usize::MAX, |record, _| {
            let record_team = record.get("team").and_then(Value::as_str);
            if record["opaque"] == true || (!single_team && (record_team.is_none() || selected.is_none())) {
                unattributed += 1;
                return Ok(true);
            }
            if selected.as_deref().is_none_or(|team| record_team.is_none_or(|owner| owner == team)) {
                tail.push_front(record);
            }
            Ok(tail.len() < limit)
        })?;
        for record in tail {
            let duplicate = record.get("message_id").and_then(Value::as_str).is_some_and(|id|
                messages.iter().any(|message| message.get("message_id").and_then(Value::as_str) == Some(id)));
            if !duplicate { messages.push_back(record); merged_legacy = true; }
        }
    }
    if merged_legacy {
        messages.make_contiguous().sort_by_cached_key(|message|
            message.get("created_at").and_then(Value::as_str)
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok()));
    }
    while messages.len() > limit { messages.pop_front(); }
    let mut value = json!({"recipient":recipient,"messages":messages});
    if unattributed > 0 { value["unattributed_legacy_records"] = json!(unattributed); }
    if malformed > 0 {
        value["malformed_records"] = json!(malformed);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct TempWorkspace(PathBuf);
    impl TempWorkspace {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "{label}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn read_missing_inbox_is_side_effect_free() {
        let ws = TempWorkspace::new("direct-inbox-missing");
        assert_eq!(
            read(ws.path(), "leader", 3, None).unwrap()["messages"],
            json!([])
        );
        assert!(!ws.path().join(".team/inbox").exists());
        assert!(read(ws.path(), "../escape", 3, None).is_err());
    }

    #[test]
    fn tails_records_and_does_not_consume_them() {
        let ws = TempWorkspace::new("direct-inbox-tail");
        // R-M5: legacy inbox reads are team-scoped (unversioned rows with no team context are
        // hidden as unattributed), so the tail/non-consuming oracle uses team-tagged rows.
        for n in 0..5 {
            append(ws.path(), "leader", &json!({"content": n, "team": "alpha"})).unwrap();
        }
        let expected = json!([
            {"content": 2, "team": "alpha"}, {"content": 3, "team": "alpha"}, {"content": 4, "team": "alpha"}
        ]);
        assert_eq!(
            read(ws.path(), "leader", 3, Some("alpha")).unwrap()["messages"],
            expected
        );
        assert_eq!(
            read(ws.path(), "leader", 3, Some("alpha")).unwrap()["messages"],
            expected
        );
    }
}
