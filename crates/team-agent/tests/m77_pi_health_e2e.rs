//! M77: a running Pi seat whose own current session settles its activity is `health: "normal"` in
//! `team-agent status`. Without that evidence neither field is guessed. Each case runs the real
//! binary against a private tmux server and an isolated HOME; no model is ever called. The seat
//! process is a stand-in named `pi`; the transcript rows keep the shape Pi 1.8.0 wrote on macmini
//! (2026-12-28), where the same readings came from the real CLI.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEAM: &str = "m77";
const SEAT: &str = "worker";
const SESSION: &str = "974ff60e-fcd7-4ccf-856d-38ad08c17357";
const ANOTHER_SESSION: &str = "5861ae2b-2fd8-4fef-b10f-ef5fecda4e3b";

/// A native image, so `ps` shows `pi` as it does for the real CLI, which sets its own process
/// title. It lives at most two minutes even if the owning test never drops.
const PI_C: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int main(void) {
    alarm(120);
    FILE *ready = fopen(getenv("FAKE_READY"), "w");
    if (!ready || fclose(ready)) return 3;
    for (;;) pause();
}
"#;

struct Seat {
    root: PathBuf,
    socket: PathBuf,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket)
            .arg("kill-server")
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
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

fn message(message: Value) -> Value {
    json!({"type": "message", "id": "e327a1df", "parentId": "63089dbf",
        "timestamp": chrono::Utc::now().to_rfc3339(), "message": message})
}

fn user() -> Value {
    message(
        json!({"role": "user", "content": [{"type": "text", "text": "Team Agent message from leader:\n\ngo"}]}),
    )
}

fn assistant(stop: &str, content: Value) -> Value {
    message(
        json!({"role": "assistant", "api": "openai-completions", "provider": "m77", "model": "m77-chat",
        "stopReason": stop, "content": content}),
    )
}

impl Seat {
    fn tmux(&self, args: &[&str]) -> String {
        stdout(
            hermetic("tmux", &self.root.join("home"))
                .args(["-f", "/dev/null", "-S"])
                .arg(&self.socket)
                .args(args)
                .output()
                .unwrap(),
        )
    }

    /// Runs `pi` under the production worker wrapper, writes the session file named `session` with
    /// `turns`, registers the seat, and returns its node from `team-agent status --json`.
    fn status(session: &str, turns: &[Value]) -> Value {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!(
            "m77-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&raw).unwrap();
        let root = raw.canonicalize().unwrap();
        let seat = Self {
            socket: root.join("t.sock"),
            root,
        };
        let (home, ws) = (seat.root.join("home"), seat.root.join("ws"));
        let sessions = home.join(".pi/agent/sessions");
        for dir in [
            &sessions,
            &ws.join(".team/runtime"),
            &ws.join(".team/m77/agents"),
            &seat.root.join("bin"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(ws.join(".team/m77/TEAM.md"), "---\nname: m77\n---\nTeam.\n").unwrap();

        let (source, binary) = (seat.root.join("pi.c"), seat.root.join("bin/pi"));
        std::fs::write(&source, PI_C).unwrap();
        stdout(
            Command::new("cc")
                .arg("-o")
                .arg(&binary)
                .arg(&source)
                .output()
                .unwrap(),
        );
        let ready = seat.root.join("ready");
        let env = BTreeMap::from([
            ("HOME".to_owned(), text(&home)),
            ("FAKE_READY".to_owned(), text(&ready)),
        ]);
        let argv = [text(&binary), "--session-id".to_owned(), SESSION.to_owned()];
        let script =
            team_agent::tmux_backend::worker_shell_wrapper_command(&argv, &ws, &env, &[], "pi");
        let spawned = (chrono::Utc::now() - chrono::Duration::seconds(5)).to_rfc3339();
        let pane = seat.tmux(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            TEAM,
            "-n",
            SEAT,
            "-c",
            &text(&ws),
            &script,
        ]);
        let pane = pane.trim();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "fixture: pi never became ready: {}",
                seat.tmux(&["capture-pane", "-p", "-t", pane])
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let rollout = sessions.join(format!("{session}.jsonl"));
        let opening = [
            json!({"type": "session", "version": 3, "id": session, "timestamp": spawned, "cwd": ws}),
            json!({"type": "session_info", "id": "0a7ad095", "parentId": null, "timestamp": spawned, "name": SEAT}),
            json!({"type": "model_change", "id": "9fa42ede", "parentId": "0a7ad095", "timestamp": spawned, "provider": "m77", "modelId": "m77-chat"}),
            json!({"type": "thinking_level_change", "id": "63089dbf", "parentId": "9fa42ede", "timestamp": spawned, "thinkingLevel": "off"}),
        ];
        let lines: String = opening
            .iter()
            .chain(turns)
            .map(|row| format!("{row}\n"))
            .collect();
        std::fs::write(&rollout, lines).unwrap();

        let state = json!({"active_team_key": TEAM, "teams": {TEAM: {
            "team_key": TEAM, "team_id": TEAM, "team_dir": ws.join(".team/m77"), "workspace": ws, "status": "running",
            "session_name": TEAM, "tmux_socket": seat.socket, "agents": {SEAT: {
                "owner_team_id": TEAM, "status": "running", "provider": "pi", "pane_id": pane, "window": SEAT,
                "session_id": SESSION, "spawn_cwd": ws, "spawned_at": spawned, "rollout_path": rollout,
            }}
        }}});
        std::fs::write(
            ws.join(".team/runtime/state.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();

        let answer = stdout(
            hermetic(env!("CARGO_BIN_EXE_team-agent"), &home)
                .current_dir(&ws)
                .args(["status", "--team", TEAM, "--workspace"])
                .arg(&ws)
                .arg("--json")
                .output()
                .unwrap(),
        );
        let status: Value = serde_json::from_str(&answer)
            .unwrap_or_else(|error| panic!("status JSON: {error}: {answer}"));
        let node = status["nodes"][0].clone();
        assert_eq!(
            (&node["name"], &node["runtime_status"]),
            (&json!(SEAT), &json!("running")),
            "fixture: the live seat is observed: {status}"
        );
        node
    }
}

/// Compared together, so a failure shows every field the caller sees.
fn assert_node(node: &Value, activity: &str, health: &str, reason: Value) {
    assert_eq!(
        json!({"activity": node["activity"], "health": node["health"], "observation_reason": node["observation_reason"]}),
        json!({"activity": activity, "health": health, "observation_reason": reason}),
        "{node}"
    );
}

#[test]
fn pi_after_a_completed_turn_is_idle_and_healthy() {
    let turns = [
        user(),
        assistant("stop", json!([{"type": "text", "text": "MOCK DONE"}])),
    ];
    assert_node(
        &Seat::status(SESSION, &turns),
        "idle",
        "normal",
        Value::Null,
    );
}

#[test]
fn pi_in_a_tool_call_is_working_and_healthy() {
    let call = json!([{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "sleep 25"}}]);
    assert_node(
        &Seat::status(SESSION, &[user(), assistant("toolUse", call)]),
        "working",
        "normal",
        Value::Null,
    );
}

#[test]
fn control_pi_before_its_first_turn_is_unknown() {
    assert_node(
        &Seat::status(SESSION, &[]),
        "unknown",
        "unknown",
        json!("activity_or_health_not_observed"),
    );
}

#[test]
fn control_pi_with_another_sessions_transcript_is_unknown() {
    let turns = [
        user(),
        assistant("stop", json!([{"type": "text", "text": "MOCK DONE"}])),
    ];
    assert_node(
        &Seat::status(ANOTHER_SESSION, &turns),
        "unknown",
        "unknown",
        json!("activity_or_health_not_observed"),
    );
}
