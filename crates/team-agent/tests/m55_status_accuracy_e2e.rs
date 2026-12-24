//! M55: `team-agent status` reports a seat's activity from the provider's own turn evidence, not from
//! the name of the pane's foreground command. Each case runs the real binary against a private tmux
//! server, an isolated HOME and a live fake provider process that publishes the evidence itself.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEAM: &str = "m55";
const SEAT: &str = "worker";
const SESSION: &str = "11111111-2222-4333-8444-555555555555";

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
    /// The production worker wrapper: a shell stays in front, the provider is its child.
    Wrapped(&'static str),
    /// The provider is the pane's own process.
    Foreground(&'static str),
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
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn workspace(&self) -> PathBuf {
        self.root.join("ws")
    }
    fn tmux(&self, args: &[&str]) -> String {
        stdout(hermetic("tmux", &self.home()).args(["-f", "/dev/null", "-S"]).arg(&self.socket).args(args).output().unwrap())
    }

    /// Runs the provider in its pane, waits for its evidence, registers the seat, and returns the
    /// seat's node from `team-agent status --json`. `transcript` is the provider's session file.
    fn status(provider: &str, pane: Pane, record: Record, transcript: Option<&[Value]>) -> Value {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!("m55-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&raw).unwrap();
        let root = raw.canonicalize().unwrap();
        let seat = Self { socket: root.join("t.sock"), root };
        let (home, ws) = (seat.home(), seat.workspace());
        for dir in [home.join(".claude/sessions"), home.join(".claude/projects/ws"), home.join(".pi/agent/sessions"),
            ws.join(".team/runtime"), ws.join(".team/m55/agents"), seat.root.join("bin")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(ws.join(".team/m55/TEAM.md"), "---\nname: m55\n---\nTeam.\n").unwrap();

        let (Pane::Wrapped(image) | Pane::Foreground(image)) = pane;
        let (source, binary) = (seat.root.join("provider.c"), seat.root.join("bin").join(image));
        std::fs::write(&source, PROVIDER_C).unwrap();
        stdout(Command::new("cc").arg("-o").arg(&binary).arg(&source).output().unwrap());

        let ready = seat.root.join("ready");
        let text = |path: &Path| path.to_string_lossy().into_owned();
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
            env.insert("FAKE_TMUX".into(), "other:@98.%99".into());
        }
        let argv = [text(&binary), "--session-id".to_owned(), SESSION.to_owned()];
        let script = match pane {
            Pane::Wrapped(_) => team_agent::tmux_backend::worker_shell_wrapper_command(&argv, &ws, &env, &[], provider),
            Pane::Foreground(_) => {
                let words: Vec<_> = env.iter().map(|(key, value)| format!("{key}={value}")).chain(argv)
                    .map(|word| format!("'{word}'")).collect();
                format!("exec env {}", words.join(" "))
            }
        };
        let spawned = chrono::Utc::now() - chrono::Duration::seconds(5);
        let pane_id = seat.tmux(&["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", "m55", "-n", SEAT, "-c", &text(&ws), &script]);
        let pane_id = pane_id.trim();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "fixture: provider never became ready: {}", seat.tmux(&["capture-pane", "-p", "-t", pane_id]));
            std::thread::sleep(Duration::from_millis(20));
        }
        let shown = seat.tmux(&["display-message", "-p", "-t", pane_id, "#{pane_current_command}"]);
        if let Record::Here(status) | Record::Elsewhere(status) = record {
            let pid = std::fs::read_to_string(&ready).unwrap();
            let written: Value = serde_json::from_slice(&std::fs::read(home.join(format!(".claude/sessions/{pid}.json"))).unwrap()).unwrap();
            let here = seat.tmux(&["display-message", "-p", "-t", pane_id, "#{session_name}:#{window_id}.#{pane_id}"]);
            let at = if let Record::Here(_) = record { here.trim() } else { "other:@98.%99" };
            assert_eq!((&written["pid"], &written["status"], &written["tmux"]), (&json!(pid.parse::<u32>().unwrap()), &json!(status), &json!(at)),
                "fixture: the provider's own registry record: {written}");
        }
        let front = if let Pane::Foreground(image) = pane { image } else { "bash" };
        assert_eq!(shown.trim(), front, "fixture: the pane's foreground command");

        let mut agent = json!({
            "owner_team_id": TEAM, "status": "running", "provider": provider, "pane_id": pane_id, "window": SEAT,
            "session_id": SESSION, "spawn_cwd": ws, "spawned_at": spawned.to_rfc3339(),
        });
        if provider == "claude" {
            agent["claude_projects_root"] = json!(home.join(".claude/projects"));
        }
        if let Some(rows) = transcript {
            let folder = if provider == "pi" { ".pi/agent/sessions" } else { ".claude/projects/ws" };
            let path = home.join(folder).join(format!("{SESSION}.jsonl"));
            let header = json!({"type": "session", "version": 3, "id": SESSION, "timestamp": spawned.to_rfc3339(), "cwd": ws});
            let lines: String = std::iter::once(&header).chain(rows).map(|row| format!("{row}\n")).collect();
            std::fs::write(&path, lines).unwrap();
            agent["rollout_path"] = json!(path);
        }
        let state = json!({"active_team_key": TEAM, "teams": {TEAM: {
            "team_key": TEAM, "team_id": TEAM, "team_dir": ws.join(".team/m55"), "workspace": ws, "status": "running",
            "session_name": "m55", "tmux_socket": seat.socket, "agents": {SEAT: agent}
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

fn assert_activity(node: &Value, expected: &str) {
    assert_eq!(node["activity"], json!(expected), "activity: {node}");
}

/// Without evidence neither field is guessed.
fn assert_unknown(node: &Value) {
    assert_eq!(json!({"activity": node["activity"], "health": node["health"]}),
        json!({"activity": "unknown", "health": "unknown"}), "no evidence: {node}");
}

#[test]
fn busy_claude_under_the_shell_wrapper_is_working() {
    assert_activity(&Seat::status("claude", Pane::Wrapped("claude"), Record::Here("busy"), None), "working");
}

#[test]
fn idle_claude_in_the_foreground_is_idle() {
    assert_activity(&Seat::status("claude", Pane::Foreground("claude.exe"), Record::Here("idle"), None), "idle");
}

#[test]
fn claude_with_a_background_shell_is_working() {
    assert_activity(&Seat::status("claude", Pane::Wrapped("claude"), Record::Here("shell"), None), "working");
}

#[test]
fn claude_waiting_for_approval_is_working() {
    assert_activity(&Seat::status("claude", Pane::Wrapped("claude"), Record::Here("waiting"), None), "working");
}

#[test]
fn pi_in_a_tool_call_under_the_shell_wrapper_is_working() {
    let now = chrono::Utc::now().to_rfc3339();
    let turn = [
        json!({"type": "message", "id": "a1", "parentId": null, "timestamp": now,
            "message": {"role": "user", "content": [{"type": "text", "text": "run it"}]}}),
        json!({"type": "message", "id": "a2", "parentId": "a1", "timestamp": now,
            "message": {"role": "assistant", "stopReason": "toolUse",
                "content": [{"type": "toolCall", "id": "t1", "name": "bash", "arguments": {"command": "sleep 60"}}]}}),
    ];
    assert_activity(&Seat::status("pi", Pane::Wrapped("pi"), Record::None, Some(&turn)), "working");
}

#[test]
fn claude_without_a_registry_record_is_unknown() {
    assert_unknown(&Seat::status("claude", Pane::Wrapped("claude"), Record::None, None));
}

#[test]
fn claude_registered_in_another_pane_is_unknown() {
    assert_unknown(&Seat::status("claude", Pane::Foreground("claude.exe"), Record::Elsewhere("busy"), None));
}

#[test]
fn control_idle_claude_under_the_shell_wrapper_is_idle() {
    assert_activity(&Seat::status("claude", Pane::Wrapped("claude"), Record::Here("idle"), None), "idle");
}
