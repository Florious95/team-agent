//! Isolated physical receiver for decoupled send/inbox contract tests.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// Shell prefix that runs a scripted Pi as the pane's Pi process (see `pi_host.js`).
pub const PI_HOST: &str = concat!("node '", env!("CARGO_MANIFEST_DIR"), "/tests/support/pi_host.js' ");

/// As `PI_HOST`, for a seat the test launches itself: the command names the seat's session.
pub fn pi_host(session: &str) -> String {
    format!("{PI_HOST}pi --session-id {session} ")
}

/// Python for a scripted Pi: an empty editor, two rulers with the footer below. Before 3.7 tmux
/// does not report bracketed paste, so the editor on screen is what tells a Pi TUI apart.
pub const PI_EDITOR: &str = r#"os.write(1, '\x1b[2J\x1b[H pi\r\n\n{0}\r\n\n{0}\r\n ~/fake  0.0%/200k  fake-model'.format('─' * 60).encode())"#;

pub struct DirectFixture {
    pub root: PathBuf,
    pub socket: String,
    /// Worker receiver; bytes land in `<root>/received`.
    pub pane: String,
    /// c28a675f: a pane registered as both leader and active worker is a
    /// leader/worker collision that is never delivered to, so the leader
    /// receiver is a distinct pane; bytes land in `<root>/leader-received`.
    pub leader_pane: String,
}

impl DirectFixture {
    /// The session named by the launch command of a `pi` worker receiver.
    pub const PI_SESSION: &'static str = "00000000-0000-4000-8000-000000000001";

    pub fn new() -> Self {
        Self::with_host("")
    }

    /// As `new`, with the worker receiver running as a Pi process.
    pub fn pi() -> Self {
        Self::with_host(&pi_host(Self::PI_SESSION))
    }

    fn with_host(host: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ta-oracle-{}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
        let socket = root.join("tmux.sock").to_string_lossy().into_owned();
        let script = root.join("receiver.py");
        let editor = if host.is_empty() { "" } else { PI_EDITOR };
        std::fs::write(
            &script,
            format!(
                r#"import os, signal, sys, tty
from pathlib import Path
signal.alarm(110)  # bounded lifetime even if the owning test never drops
tty.setraw(0)
os.write(1, b'\x1b[?2004h')
{editor}
root = Path({root:?})
name = sys.argv[1]
with (root / name).open('ab', buffering=0) as out:
    (root / (name + '.ready')).touch()
    while True:
        out.write(os.read(0, 65536))
"#,
                root = root.to_string_lossy()
            ),
        )
        .unwrap();
        let output = Command::new("tmux")
            .args([
                "-S",
                &socket,
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-s",
                "oracle",
                "-c",
            ])
            .arg(&root)
            .arg(format!("exec {host}python3 '{}' received", script.display()))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pane = String::from_utf8(output.stdout).unwrap().trim().to_string();
        let output = Command::new("tmux")
            .args(["-S", &socket, "new-window", "-d", "-P", "-F", "#{pane_id}", "-t", "oracle"])
            .arg(format!("python3 '{}' leader-received", script.display()))
            .output()
            .unwrap();
        let fixture = Self {
            root,
            socket,
            pane,
            leader_pane: String::from_utf8(output.stdout).unwrap().trim().into(),
        };
        assert!(
            output.status.success() && fixture.leader_pane.starts_with('%'),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fixture.wait_for(|| fixture.root.join("received.ready").exists()
            && fixture.root.join("leader-received.ready").exists());
        fixture.set_state(&json!({
            "active_team_key": "current",
            "teams": {"current": {
                "team_id": "current", "status": "stopped", "tmux_socket": fixture.socket,
                "leader": {"pane_id": fixture.leader_pane},
                "agents": {"worker-1": {"status": "running", "pane_id": fixture.pane}}
            }}
        }));
        fixture
    }

    pub fn set_state(&self, state: &Value) {
        std::fs::write(
            self.root.join(".team/runtime/state.json"),
            serde_json::to_vec(state).unwrap(),
        )
        .unwrap();
    }

    pub fn wait_for(&self, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "physical receiver timed out: {:?}",
                std::fs::read(self.root.join("received"))
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The worker pane received `text` as one bracketed paste plus Enter.
    pub fn received(&self, text: &str) {
        self.received_in("received", text);
    }

    /// The distinct leader pane received `text` as one bracketed paste plus Enter.
    pub fn leader_received(&self, text: &str) {
        self.received_in("leader-received", text);
    }

    fn received_in(&self, file: &str, text: &str) {
        let expected = format!("\x1b[200~{text}\x1b[201~\r").into_bytes();
        let path = self.root.join(file);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !std::fs::read(&path)
            .unwrap_or_default()
            .windows(expected.len())
            .any(|bytes| bytes == expected)
        {
            assert!(
                Instant::now() < deadline,
                "physical receiver {file} timed out: {:?}",
                String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default())
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Draws an empty Claude composer on the worker pane. The receiver program only records input,
    /// so without this the pane is a Claude seat whose composer has not appeared.
    pub fn show_claude_composer(&self) {
        use std::io::Write;
        let tmux = |args: &[&str]| {
            let out = Command::new("tmux").args(["-S", &self.socket]).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        let tty = tmux(&["display-message", "-p", "-t", &self.pane, "#{pane_tty}"]);
        let rule = "─".repeat(40);
        write!(std::fs::OpenOptions::new().write(true).open(tty.trim()).unwrap(),
            "\x1b[2J\x1b[HClaude Code\r\n{rule}\r\n❯ \r\n{rule}\r\n").unwrap();
        self.wait_for(|| tmux(&["capture-pane", "-p", "-t", &self.pane]).matches(&rule).count() == 2);
    }

    /// Durable inbox records of `recipient` in this fixture's team, read through the store's public
    /// reader: the C3 segment layout (`.team/inbox/<team>/<recipient>/NNNNNNNN.jsonl`) is the
    /// implementation's choice, not part of these oracles.
    pub fn inbox(&self, recipient: &str) -> Vec<Value> {
        team_agent::inbox_store::read(&self.root, recipient, 10_000, Some("current"))
            .unwrap()["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Every inbox file's bytes, keyed by path. Append-only means each earlier value is a prefix
    /// of the later one.
    pub fn inbox_bytes(&self) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() { walk(&path, out); } else if path.extension().is_some_and(|e| e == "jsonl") {
                    out.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(&self.root.join(".team/inbox"), &mut out);
        out
    }
}

impl Drop for DirectFixture {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
