//! Read-only forward pages over committed segments. A public cursor identifies
//! a frame, never a byte position or a submission receipt.
use super::{codec, open, reverse_lines, root, segments, selected_team, RecordRef};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const NOT_FOUND: &str = "cursor_not_found: this inbox no longer has the record for this cursor; choose --after 0 or --after end explicitly";

pub(crate) fn valid_cursor(value: &str) -> bool {
    matches!(value, "0" | "end")
        || value.strip_prefix("ic1_").is_some_and(|hex| {
            hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

struct Journal<'a> {
    root: PathBuf,
    team: Option<&'a str>,
    recipient: &'a str,
    scope: Sha256,
}

struct Start {
    segment: u64,
    offset: u64,
    expected: Option<u64>,
}

fn next_sequence(value: &Value) -> Option<u64> {
    if value["opaque"] == true {
        return None;
    }
    value["seq"].as_u64()?.checked_add(1)
}

impl Journal<'_> {
    fn cursor(&self, frame: &[u8]) -> String {
        let digest = self.scope.clone().chain_update(frame).finalize();
        let mut cursor = format!("ic1_{digest:x}");
        cursor.truncate(4 + 32);
        cursor
    }

    fn visible(&self, value: &Value) -> bool {
        value["opaque"] == true
            || (self.team.is_none_or(|team| value["team"] == team)
                && value["recipient"]
                    .as_str()
                    .is_none_or(|r| r == self.recipient))
    }

    // Check the actual frame on every read, including while waiting. Scanning
    // backwards normally needs only the last line when the reader is caught up.
    fn locate(&self, paths: &[(u64, PathBuf)], cursor: &mut String) -> Result<Start, String> {
        if cursor != "0" {
            for (segment, path) in paths.iter().rev() {
                let mut found = None;
                reverse_lines(path, |offset, line| {
                    let token = self.cursor(line);
                    if cursor != "end" && *cursor != token {
                        return Ok(true);
                    }
                    let Ok(value) = codec::decode(line) else {
                        return Ok(true);
                    };
                    if !self.visible(&value) {
                        return Ok(true);
                    }
                    *cursor = token;
                    found = Some(Start {
                        segment: *segment,
                        offset: offset + line.len() as u64,
                        expected: next_sequence(&value),
                    });
                    Ok(false)
                })?;
                if let Some(start) = found {
                    return Ok(start);
                }
            }
            if cursor != "end" {
                return Err(NOT_FOUND.into());
            }
            *cursor = "0".into();
        }
        Ok(Start {
            segment: 0,
            offset: 0,
            expected: Some(1),
        })
    }

    fn page(&self, cursor: &mut String, limit: usize) -> Result<(Vec<Value>, usize), String> {
        let paths = segments(&self.root)?;
        let start = self.locate(&paths, cursor)?;
        let mut expected = start.expected;
        let mut messages = Vec::new();
        let mut malformed = 0;
        let mut line = Vec::new();
        'segments: for (segment, path) in paths {
            if segment < start.segment {
                continue;
            }
            let mut file = open(&path, false)?;
            let mut offset = 0;
            if segment == start.segment {
                offset = file
                    .seek(SeekFrom::Start(start.offset))
                    .map_err(|e| e.to_string())?;
            }
            let mut reader = BufReader::new(file);
            loop {
                line.clear();
                reader
                    .read_until(b'\n', &mut line)
                    .map_err(|e| e.to_string())?;
                if !line.ends_with(b"\n") {
                    break;
                }
                let position = offset;
                offset += line.len() as u64;
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(mut value) = codec::decode(&line) else {
                    malformed += 1;
                    continue;
                };
                // Check the physical sequence before filtering other teams.
                if value["opaque"] != true {
                    if let (Some(want), Some(seq)) = (expected, value["seq"].as_u64()) {
                        if seq != want {
                            if messages.is_empty() {
                                return Err(format!("seq_gap: expected {want}, found {seq}"));
                            }
                            break 'segments;
                        }
                    }
                }
                expected = next_sequence(&value);
                if !self.visible(&value) {
                    continue;
                }
                if value["submission_tracking"] == 1 {
                    let reference = RecordRef::from_frame(segment, position, &line, &value);
                    crate::station::send::project_submission_rescue(
                        &reference.submission_path(&self.root),
                        &mut value,
                    )?;
                }
                *cursor = self.cursor(&line);
                value["cursor"] = json!(cursor);
                messages.push(value);
                if messages.len() == limit {
                    break 'segments;
                }
            }
        }
        Ok((messages, malformed))
    }
}

pub(crate) fn read_after(
    workspace: &Path,
    recipient: &str,
    limit: usize,
    team: Option<&str>,
    after: &str,
    wait: Option<u64>,
) -> Result<Value, String> {
    let team = selected_team(workspace, team)?;
    let mut scope = Sha256::new();
    scope.update(b"team-agent/inbox/cursor/v1\0");
    for field in [team.as_deref().unwrap_or_default(), recipient] {
        scope.update((field.len() as u64).to_be_bytes());
        scope.update(field.as_bytes());
    }
    let journal = Journal {
        root: root(workspace, recipient, team.as_deref())?,
        team: team.as_deref(),
        recipient,
        scope,
    };
    let deadline = Instant::now() + Duration::from_secs(wait.unwrap_or_default());
    let mut cursor = after.to_owned();
    loop {
        let (messages, malformed) = journal.page(&mut cursor, limit)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !messages.is_empty() || remaining.is_zero() {
            let mut page = json!({"recipient":recipient,"messages":messages,"cursor":cursor});
            if malformed > 0 {
                page["malformed_records"] = json!(malformed);
            }
            return Ok(page);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}
