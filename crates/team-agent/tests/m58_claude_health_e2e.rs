//! M58: a running Claude seat whose own session registry record matches its pane is `health: "normal"`
//! in `team-agent status`, whatever turn state the record holds. Without a matching record neither
//! activity nor health is guessed. Each case runs the real binary against a private tmux server, an
//! isolated HOME and a live fake `claude` that publishes the record itself; no model is ever called.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEAM: &str = "m58";
const SEAT: &str = "worker";
const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const ELSEWHERE: &str = "other:@98.%99";

/// A native image, so `ps` and tmux see the provider's own name rather than an interpreter's. With
/// FAKE_STATUS set it registers itself as Claude does: `$HOME/.claude/sessions/<own pid>.json`.
/// It lives at most two minutes even if the owning test never drops.
const PROVIDER_C: &str = r##"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
static void publish(const char *path, const char *text) {
    char tmp[2048];
    snprintf(tmp, sizeof tmp, "%s.tmp", path);
    FILE *out = fopen(tmp, "w");
    if (!out || fputs(text, out) < 0 || fclose(out) || rename(tmp, path)) exit(3);
}
int main(void) {
    alarm(120);
    char path[2048], text[4096], at[512] = "";
    const char *status = getenv("FAKE_STATUS"), *elsewhere = getenv("FAKE_TMUX");
    if (status) {
        if (elsewhere) {
            snprintf(at, sizeof at, "%s", elsewhere);
        } else {
            FILE *tmux = popen("tmux -S \"$FAKE_SOCKET\" display-message -p -t \"$TMUX_PANE\" "
                               "'#{session_name}:#{window_id}.#{pane_id}'", "r");
            if (!tmux || !fgets(at, sizeof at, tmux) || pclose(tmux)) exit(4);
            at[strcspn(at, "\n")] = 0;
        }
        long long now = (long long)time(NULL) * 1000;
        snprintf(text, sizeof text,
            "{\"pid\":%d,\"sessionId\":\"%s\",\"cwd\":\"%s\",\"startedAt\":%lld,\"kind\":\"interactive\","
            "\"status\":\"%s\",%s\"updatedAt\":%lld,\"tmux\":\"%s\"}",
            (int)getpid(), getenv("FAKE_SESSION"), getenv("FAKE_CWD"), now, status,
            strcmp(status, "waiting") ? "" : "\"waitingFor\":\"permission prompt\",", now, at);
        snprintf(path, sizeof path, "%s/.claude/sessions/%d.json", getenv("HOME"), (int)getpid());
        publish(path, text);
    }
    snprintf(text, sizeof text, "%d", (int)getpid());
    publish(getenv("FAKE_READY"), text);
    for (;;) pause();
}
"##;

#[derive(Clone, Copy)]
enum Pane {
    /// The production worker wrapper: `bash` stays in front, Claude is its child.
    Wrapped,
    /// Claude is the pane's own process, shown by tmux as `claude.exe`.
    Foreground,
}

#[derive(Clone, Copy)]
enum Record {
    None,
    /// Registered with this pane's coordinates.
    Here(&'static str),
    /// Registered with another pane's coordinates.
    Elsewhere(&'static str),
}

struct Seat {
    root: PathBuf,
    socket: PathBuf,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let _ = Command::new("tmux").arg("-S").arg(&self.socket).arg("kill-server").output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Nothing is inherited but the toolchain basics.
fn hermetic(program: impl AsRef<std::ffi::OsStr>, home: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    for key in ["PATH", "TMPDIR", "USER", "LANG"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("HOME", home).env("SHELL", "/bin/bash");
    command
}

impl Seat {
    fn tmux(&self, args: &[&str]) -> String {
        stdout(hermetic("tmux", &self.root.join("home")).args(["-f", "/dev/null", "-S"]).arg(&self.socket).args(args).output().unwrap())
    }

    /// Runs the fake Claude in its pane, waits for its record, registers the seat, and returns the
    /// seat's node from `team-agent status --json`.
    fn status(pane: Pane, record: Record) -> Value {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!("m58-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&raw).unwrap();
        let root = raw.canonicalize().unwrap();
        let seat = Self { socket: root.join("t.sock"), root };
        let (home, ws) = (seat.root.join("home"), seat.root.join("ws"));
        for dir in [home.join(".claude/sessions"), home.join(".claude/projects"), ws.join(".team/runtime"),
            ws.join(".team/m58/agents"), seat.root.join("bin")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(ws.join(".team/m58/TEAM.md"), "---\nname: m58\n---\nTeam.\n").unwrap();

        let (image, front) = match pane {
            Pane::Wrapped => ("claude", "bash"),
            Pane::Foreground => ("claude.exe", "claude.exe"),
        };
        let (source, binary) = (seat.root.join("provider.c"), seat.root.join("bin").join(image));
        std::fs::write(&source, PROVIDER_C).unwrap();
        stdout(Command::new("cc").arg("-o").arg(&binary).arg(&source).output().unwrap());

        let ready = seat.root.join("ready");
        let mut env = BTreeMap::from([
            ("HOME".to_owned(), text(&home)),
            ("FAKE_READY".to_owned(), text(&ready)),
            ("FAKE_SOCKET".to_owned(), text(&seat.socket)),
            ("FAKE_SESSION".to_owned(), SESSION.to_owned()),
            ("FAKE_CWD".to_owned(), text(&ws)),
        ]);
        if let Record::Here(status) | Record::Elsewhere(status) = record {
            env.insert("FAKE_STATUS".into(), status.into());
        }
        if let Record::Elsewhere(_) = record {
            env.insert("FAKE_TMUX".into(), ELSEWHERE.into());
        }
        let argv = [text(&binary), "--session-id".to_owned(), SESSION.to_owned()];
        let script = match pane {
            Pane::Wrapped => team_agent::tmux_backend::worker_shell_wrapper_command(&argv, &ws, &env, &[], "claude"),
            Pane::Foreground => {
                let words: Vec<_> = env.iter().map(|(key, value)| format!("{key}={value}")).chain(argv)
                    .map(|word| format!("'{word}'")).collect();
                format!("exec env {}", words.join(" "))
            }
        };
        let spawned = chrono::Utc::now() - chrono::Duration::seconds(5);
        let pane_id = seat.tmux(&["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", TEAM, "-n", SEAT, "-c", &text(&ws), &script]);
        let pane_id = pane_id.trim();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "fixture: claude never became ready: {}", seat.tmux(&["capture-pane", "-p", "-t", pane_id]));
            std::thread::sleep(Duration::from_millis(20));
        }

        // The preconditions of every case: the pane's front command and the record Claude wrote.
        let shown = seat.tmux(&["display-message", "-p", "-t", pane_id, "#{pane_current_command}"]);
        assert_eq!(shown.trim(), front, "fixture: the pane's foreground command");
        let pid: u32 = std::fs::read_to_string(&ready).unwrap().parse().unwrap();
        let written = std::fs::read(home.join(format!(".claude/sessions/{pid}.json"))).ok()
            .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap());
        let here = seat.tmux(&["display-message", "-p", "-t", pane_id, "#{session_name}:#{window_id}.#{pane_id}"]);
        let expected = match record {
            Record::None => None,
            Record::Here(status) => Some(json!([pid, status, here.trim()])),
            Record::Elsewhere(status) => Some(json!([pid, status, ELSEWHERE])),
        };
        assert_eq!(written.map(|entry| json!([entry["pid"], entry["status"], entry["tmux"]])), expected, "fixture: Claude's registry record");

        let state = json!({"active_team_key": TEAM, "teams": {TEAM: {
            "team_key": TEAM, "team_id": TEAM, "team_dir": ws.join(".team/m58"), "workspace": ws, "status": "running",
            "session_name": TEAM, "tmux_socket": seat.socket, "agents": {SEAT: {
                "owner_team_id": TEAM, "status": "running", "provider": "claude", "pane_id": pane_id, "window": SEAT,
                "session_id": SESSION, "spawn_cwd": ws, "spawned_at": spawned.to_rfc3339(),
                "claude_projects_root": home.join(".claude/projects"),
            }}
        }}});
        std::fs::write(ws.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();

        let answer = stdout(hermetic(env!("CARGO_BIN_EXE_team-agent"), &home).current_dir(&ws)
            .args(["status", "--team", TEAM, "--workspace"]).arg(&ws).arg("--json").output().unwrap());
        let status: Value = serde_json::from_str(&answer).unwrap_or_else(|error| panic!("status JSON: {error}: {answer}"));
        let node = status["nodes"][0].clone();
        assert_eq!((&node["name"], &node["runtime_status"]), (&json!(SEAT), &json!("running")), "fixture: the live seat is observed: {status}");
        node
    }
}

/// Compared together, so a failure shows every field the caller sees.
fn assert_node(node: &Value, activity: &str, health: &str, reason: Value) {
    assert_eq!(
        json!({"activity": node["activity"], "health": node["health"], "observation_reason": node["observation_reason"]}),
        json!({"activity": activity, "health": health, "observation_reason": reason}), "{node}");
}

fn assert_healthy(pane: Pane, status: &'static str, activity: &str) {
    assert_node(&Seat::status(pane, Record::Here(status)), activity, "normal", Value::Null);
}

fn assert_unobserved(pane: Pane, record: Record) {
    assert_node(&Seat::status(pane, record), "unknown", "unknown", json!("activity_or_health_not_observed"));
}

#[test]
fn idle_claude_in_the_foreground_is_healthy() {
    assert_healthy(Pane::Foreground, "idle", "idle");
}

#[test]
fn idle_claude_under_the_shell_wrapper_is_healthy() {
    assert_healthy(Pane::Wrapped, "idle", "idle");
}

#[test]
fn busy_claude_in_the_foreground_is_healthy() {
    assert_healthy(Pane::Foreground, "busy", "working");
}

#[test]
fn busy_claude_under_the_shell_wrapper_is_healthy() {
    assert_healthy(Pane::Wrapped, "busy", "working");
}

#[test]
fn claude_waiting_for_approval_is_healthy() {
    assert_healthy(Pane::Wrapped, "waiting", "working");
}

#[test]
fn claude_with_a_background_shell_is_healthy() {
    assert_healthy(Pane::Wrapped, "shell", "working");
}

#[test]
fn control_claude_without_a_record_is_unknown() {
    assert_unobserved(Pane::Foreground, Record::None);
    assert_unobserved(Pane::Wrapped, Record::None);
}

#[test]
fn control_claude_registered_in_another_pane_is_unknown() {
    assert_unobserved(Pane::Foreground, Record::Elsewhere("idle"));
    assert_unobserved(Pane::Wrapped, Record::Elsewhere("busy"));
}
