#![allow(dead_code)]
//! Fixture for the inbox --after / --wait contracts. Records come from the
//! production writer or codec; every read goes through the built CLI. The whole
//! private tree (workspace, home, temp) is comparable, so any write is visible.
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use team_agent::{
    inbox_store::{self as inbox, StoredRecord},
    station::codec,
};

pub const NOT_FOUND: &str = "cursor_not_found: this inbox no longer has the record for this cursor; choose --after 0 or --after end explicitly";
pub const INVALID: &str = "invalid_cursor: use 0, end, or a cursor returned by inbox --after";
/// Well formed, never issued.
pub const UNKNOWN: &str = "ic1_00000000000000000000000000000000";
const STORAGE_KEYS: [&str; 9] = [
    "checksum",
    "requires",
    "v",
    "seq",
    "submission_tracking",
    "record_ref",
    "dedupe_key",
    "request_id",
    "provenance",
];
static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Fixture(PathBuf);

impl Fixture {
    pub fn new(teams: &[&str]) -> Self {
        let root = loop {
            let path = std::env::temp_dir().join(format!(
                "inbox-cursor-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path.canonicalize().unwrap(),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create {path:?}: {e}"),
            }
        };
        let fixture = Self(root);
        for dir in [
            "io",
            "box/ws/.team/runtime",
            "box/home",
            "box/tmp",
            "box/bin",
        ] {
            fs::create_dir_all(fixture.0.join(dir)).unwrap();
        }
        fixture.teams(teams);
        fixture
    }

    pub fn alpha() -> Self {
        Self::new(&["alpha"])
    }

    pub fn teams(&self, teams: &[&str]) {
        let teams: serde_json::Map<String, Value> = teams
            .iter()
            .map(|team| {
                let row = json!({"status": "alive", "agents": {"worker": {}}});
                (team.to_string(), row)
            })
            .collect();
        let state = json!({"active_team_key": "alpha", "teams": teams});
        let path = self.ws().join(".team/runtime/state.json");
        let next = path.with_extension("next");
        fs::write(&next, state.to_string()).unwrap();
        fs::rename(next, path).unwrap();
    }

    pub fn ws(&self) -> PathBuf {
        self.0.join("box/ws")
    }

    pub fn log(&self, team: &str, to: &str) -> PathBuf {
        self.ws().join(".team/inbox").join(team).join(to)
    }

    pub fn segment(&self, n: u64) -> PathBuf {
        self.log("alpha", "leader").join(format!("{n:08}.jsonl"))
    }

    /// The production writer. The record is durable when this returns.
    pub fn store_to(&self, team: &str, to: &str, text: &str) -> StoredRecord {
        let record = inbox::record("worker", to, text, Some(team), "message");
        let stored = inbox::store(&self.ws(), to, &record).unwrap();
        assert!(!stored.duplicate);
        stored
    }

    pub fn store(&self, text: &str) -> StoredRecord {
        self.store_to("alpha", "leader", text)
    }

    /// Append exact bytes to a segment, for damage a writer would never produce.
    pub fn raw_to(&self, team: &str, to: &str, segment: u64, bytes: &[u8]) {
        let dir = self.log(team, to);
        fs::create_dir_all(&dir).unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{segment:08}.jsonl")))
            .unwrap();
        file.write_all(bytes).unwrap();
        file.sync_data().unwrap();
    }

    pub fn raw(&self, segment: u64, bytes: &[u8]) {
        self.raw_to("alpha", "leader", segment, bytes);
    }

    pub fn snapshot(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn visit(dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, out);
                    out.insert(path, None);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    out.insert(path, Some(bytes));
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(&self.0.join("box"), &mut out);
        out
    }

    pub fn spawn(&self, args: &[&str]) -> Running {
        let io = self
            .0
            .join("io")
            .join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
        let (out, err) = (io.with_extension("out"), io.with_extension("err"));
        let root = self.0.join("box");
        let child = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args(args)
            .current_dir(self.ws())
            .env_clear()
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("TMUX_TMPDIR", root.join("tmp"))
            .env("TEAM_AGENT_TEST_TMP", root.join("tmp"))
            .env("PATH", root.join("bin"))
            .env("LANG", "C")
            .env("TZ", "UTC")
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .spawn()
            .unwrap();
        Running { child, out, err }
    }

    pub fn run(&self, args: &[&str]) -> Done {
        self.spawn(args).finish(Duration::from_secs(30))
    }

    pub fn reader(&self, team: &str, to: &str, tail: &[&str]) -> Running {
        let mut args = vec!["inbox", to, "--team", team, "--json"];
        args.extend_from_slice(tail);
        self.spawn(&args)
    }

    pub fn page_of(&self, team: &str, to: &str, tail: &[&str]) -> Page {
        self.reader(team, to, tail)
            .finish(Duration::from_secs(30))
            .page(to)
    }

    pub fn page(&self, tail: &[&str]) -> Page {
        self.page_of("alpha", "leader", tail)
    }

    pub fn after(&self, cursor: &str) -> Page {
        self.page(&["--after", cursor, "-n", "100"])
    }

    /// The refusal leaves the whole tree unchanged, including error logs.
    pub fn refused_of(&self, team: &str, to: &str, tail: &[&str], message: &str) {
        let before = self.snapshot();
        self.reader(team, to, tail)
            .finish(Duration::from_secs(30))
            .refused(message);
        assert!(self.snapshot() == before, "{tail:?} wrote something");
    }

    pub fn refused(&self, tail: &[&str], message: &str) {
        self.refused_of("alpha", "leader", tail, message);
    }

    /// Default mode: everything available, the oracle for row fields.
    pub fn default_rows(&self) -> Vec<Value> {
        let done = self.run(&["inbox", "leader", "--team", "alpha", "-n", "100", "--json"]);
        assert_eq!(done.code, 0, "{done:?}");
        done.json()["messages"].as_array().unwrap().clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Running {
    child: Child,
    out: PathBuf,
    err: PathBuf,
}

impl Running {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn assert_waiting(&mut self) {
        if let Some(status) = self.child.try_wait().unwrap() {
            let done = self.done(status.code());
            panic!("reader returned instead of waiting: {done:?}");
        }
    }

    pub fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn done(&self, code: Option<i32>) -> Done {
        Done {
            code: code.expect("CLI ended by a signal"),
            stdout: fs::read_to_string(&self.out).unwrap(),
            stderr: fs::read_to_string(&self.err).unwrap(),
        }
    }

    pub fn finish(&mut self, limit: Duration) -> Done {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return self.done(status.code());
            }
            assert!(
                Instant::now() < deadline,
                "CLI still running after {limit:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug)]
pub struct Done {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Done {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }

    /// One successful cursor-mode answer, with every shape rule checked.
    pub fn page(self, to: &str) -> Page {
        assert_eq!(self.code, 0, "{self:?}");
        assert_eq!(self.stderr, "");
        let value = self.json();
        for key in value.as_object().unwrap().keys() {
            assert!(
                ["recipient", "messages", "cursor", "malformed_records"].contains(&key.as_str()),
                "unexpected field {key}: {value}"
            );
        }
        assert_eq!(value["recipient"], to);
        let malformed = value.get("malformed_records").map_or(0, |count| {
            let count = count.as_u64().unwrap();
            assert!(count > 0, "malformed_records is omitted when zero: {value}");
            count
        });
        let cursor = value["cursor"].as_str().unwrap().to_owned();
        let rows = value["messages"].as_array().unwrap().clone();
        for row in &rows {
            assert_issued(row["cursor"].as_str().unwrap());
            for key in STORAGE_KEYS {
                assert!(row.get(key).is_none(), "storage key {key}: {row}");
            }
        }
        match rows.last() {
            Some(last) => assert_eq!(last["cursor"], cursor.as_str(), "{value}"),
            None if cursor == "0" => {}
            None => assert_issued(&cursor),
        }
        Page {
            rows,
            cursor,
            malformed,
        }
    }

    /// The standard usage envelope, exactly, with no partial answer.
    pub fn refused(&self, message: &str) {
        assert_eq!(self.code, 2, "expected {message}: {self:?}");
        assert_eq!(self.stderr, "");
        let value = self.json();
        let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(sorted, ["action", "error", "log", "ok"], "{value}");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], format!("usage error: {message}"));
        assert_eq!(value["log"], "");
        let action = value["action"].as_str().unwrap();
        assert!(action.contains("team-agent inbox --help"), "{value}");
    }
}

#[derive(Debug)]
pub struct Page {
    pub rows: Vec<Value>,
    pub cursor: String,
    pub malformed: u64,
}

impl Page {
    pub fn texts(&self) -> Vec<&str> {
        self.rows
            .iter()
            .map(|row| row["content"].as_str().unwrap_or("<opaque>"))
            .collect()
    }

    pub fn cursors(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| row["cursor"].as_str().unwrap().to_owned())
            .collect()
    }

    pub fn without_cursors(&self) -> Vec<Value> {
        let mut rows = self.rows.clone();
        for row in &mut rows {
            row.as_object_mut().unwrap().remove("cursor");
        }
        rows
    }

    pub fn assert_nothing_new(&self, cursor: &str) {
        assert!(self.rows.is_empty(), "{self:?}");
        assert_eq!(self.cursor, cursor);
    }
}

pub fn assert_issued(cursor: &str) {
    let hex = cursor.strip_prefix("ic1_").unwrap_or("");
    assert!(
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "not an issued cursor: {cursor}"
    );
}

/// A fixed record: the same arguments always give the same bytes.
pub fn frame_for(team: &str, text: &str, seq: u64) -> Vec<u8> {
    let record = json!({
        "v": 1, "kind": "message", "message_id": format!("m-{text}"),
        "created_at": "2026-12-22T00:00:00+00:00", "sender": "worker",
        "recipient": "leader", "team": team, "content": text,
    });
    codec::encode(&record, seq).unwrap()
}

pub fn frame(text: &str, seq: u64) -> Vec<u8> {
    frame_for("alpha", text, seq)
}

/// Same length, still JSON, wrong checksum.
pub fn corrupt(frame: &[u8]) -> Vec<u8> {
    let text = String::from_utf8(frame.to_vec()).unwrap();
    let damaged = text.replacen("\"sender\":\"worker\"", "\"sender\":\"wOrker\"", 1);
    assert_ne!(damaged, text);
    damaged.into_bytes()
}
