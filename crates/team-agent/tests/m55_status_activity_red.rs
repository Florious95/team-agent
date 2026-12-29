//! M55: a terminal seat's activity comes only from the provider's own evidence for that seat, never
//! from the pane's foreground command. This file covers what m55_status_accuracy_e2e.rs leaves open:
//! records that must not be believed, custom config directories, nested Claudes, Pi turn changes,
//! providers without evidence, and the explanation a running seat then carries.
//!
//! M58: the Claude record that settles a seat's activity also makes its health normal, without an
//! explanation. While the activity is unknown so is the health.
//!
//! M77: the same holds for a legacy Pi seat, whose evidence is the latest turn of its own session.
//!
//! Each case runs the real binary, private tmux and live processes under an isolated HOME. The test
//! writes the registry records itself, so one live seat can be judged under many records.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TEAM: &str = "m55";
const SEAT: &str = "worker";
const SESSION: &str = "11111111-2222-4333-8444-555555555555";
/// Sits in every record: registry content never reaches the output.
const PRIVATE: &str = "PRIVATE-RECORD-DETAIL";

/// `<image> <pid file> [command...]`: starts the command as its child, publishes its own pid, then
/// waits. It lives at most two minutes even if the owning test never drops.
const PROVIDER_C: &str = r##"
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int main(int argc, char **argv) {
    alarm(120);
    if (argc > 2 && fork() == 0) { execvp(argv[2], argv + 2); _exit(9); }
    char tmp[2048];
    snprintf(tmp, sizeof tmp, "%s.tmp", argv[1]);
    FILE *out = fopen(tmp, "w");
    if (!out || fprintf(out, "%d", (int)getpid()) < 0 || fclose(out) || rename(tmp, argv[1])) exit(3);
    for (;;) pause();
}
"##;

#[derive(Clone, Copy, Debug)]
enum Front {
    /// Like the production worker wrapper: a shell stays in front, the provider is its child.
    Shell,
    /// The provider is the pane's own process.
    Provider,
}

struct Seat {
    root: PathBuf,
    provider: String,
    pane: String,
}

impl Drop for Seat {
    fn drop(&mut self) {
        let _ = Command::new("tmux").arg("-S").arg(self.root.join("t.sock")).arg("kill-server").output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn alive(pid: u32) -> bool {
    Command::new("/bin/ps").args(["-p", &pid.to_string()]).output().unwrap().status.success()
}

impl Seat {
    /// A live seat of this provider. With `nested`, its process runs a shell that runs a second one.
    fn start(provider: &str, image: &str, front: Front, nested: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!("m55a-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(raw.join("home")).unwrap();
        let mut seat = Self { root: raw.canonicalize().unwrap(), provider: provider.into(), pane: String::new() };
        write(&seat.root.join("ws/.team/m55/TEAM.md"), "---\nname: m55\n---\nTeam.\n");
        let (source, binary) = (seat.root.join("provider.c"), seat.root.join("bin").join(image));
        write(&source, PROVIDER_C);
        std::fs::create_dir_all(seat.root.join("bin")).unwrap();
        stdout(Command::new("cc").arg("-o").arg(&binary).arg(&source).output().unwrap());

        let mut run = format!("'{}' '{}'", text(&binary), text(seat.root.join("outer")));
        if nested {
            run += &format!(" /bin/sh -c '\"{}\" \"{}\"; true'", text(&binary), text(seat.root.join("inner")));
        }
        let run = match front {
            Front::Shell => format!("{run}; true"),
            Front::Provider => format!("exec {run}"),
        };
        seat.pane = seat.tmux(&["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", "m55", "-n", SEAT, "-c", &text(seat.root.join("ws")), &run]);
        seat.pid("outer");
        if nested {
            seat.pid("inner");
        }
        let shown = seat.tmux(&["display-message", "-p", "-t", &seat.pane, "#{pane_current_command}"]);
        assert_eq!(shown, if let Front::Shell = front { "bash" } else { image }, "fixture: the pane's foreground command");
        seat
    }

    fn claude(front: Front) -> Self {
        Self::start("claude", "claude", front, false)
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command.env_clear();
        for key in ["PATH", "TMPDIR", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.env("HOME", self.root.join("home")).env("SHELL", "/bin/bash").current_dir(self.root.join("ws"));
        command
    }

    fn tmux(&self, args: &[&str]) -> String {
        let output = self.command("tmux").args(["-f", "/dev/null", "-S"]).arg(self.root.join("t.sock")).args(args).output();
        stdout(output.unwrap()).trim().to_owned()
    }

    fn pid(&self, who: &str) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(pid) = std::fs::read_to_string(self.root.join(who)) {
                return pid.parse().unwrap();
            }
            assert!(Instant::now() < deadline, "fixture: {who} never became ready");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn config(&self) -> PathBuf {
        self.root.join("home/.claude")
    }

    /// Claude's own record for this pid, in this seat's pane.
    fn record(&self, pid: u32, status: &str) -> Value {
        json!({"pid": pid, "sessionId": SESSION, "cwd": PRIVATE, "kind": "interactive", "status": status,
            "updatedAt": 1_800_000_000_000_i64, "tmux": format!("m55:@0.{}", self.pane)})
    }

    fn register(&self, config: &Path, pid: u32, record: &str) {
        write(&config.join(format!("sessions/{pid}.json")), record);
    }

    /// The seat's node from `status --json`, with `extra` added to its stored registration.
    fn node(&self, extra: Value) -> Value {
        let ws = self.root.join("ws");
        let mut agent = json!({"owner_team_id": TEAM, "status": "running", "provider": self.provider, "pane_id": self.pane,
            "window": SEAT, "session_id": SESSION, "spawn_cwd": ws, "spawned_at": "2026-01-01T00:00:00Z"});
        agent.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let state = json!({"active_team_key": TEAM, "teams": {TEAM: {"team_key": TEAM, "team_id": TEAM,
            "team_dir": ws.join(".team/m55"), "workspace": ws, "status": "running", "session_name": "m55",
            "tmux_socket": self.root.join("t.sock"), "agents": {SEAT: agent}}}});
        write(&ws.join(".team/runtime/state.json"), &state.to_string());
        let output = self.command(env!("CARGO_BIN_EXE_team-agent"))
            .args(["status", "--team", TEAM, "--json", "--workspace"]).arg(&ws).output();
        let answer = stdout(output.unwrap());
        assert!(!answer.contains(PRIVATE), "registry content reached the output: {answer}");
        let node = serde_json::from_str::<Value>(&answer).unwrap()["nodes"][0].clone();
        assert_eq!((&node["name"], &node["runtime_status"]), (&json!(SEAT), &json!("running")), "fixture: the live seat is observed: {answer}");
        node
    }

    fn activity(&self, extra: Value) -> String {
        self.node(extra)["activity"].as_str().unwrap().to_owned()
    }

    /// Activity, health and the explanation together, so a failure shows all the caller sees.
    fn reading(&self, extra: Value) -> String {
        let node = self.node(extra);
        let reason = node.get("observation_reason").map_or("no reason", |reason| reason.as_str().unwrap());
        let next = if node.get("next_action").is_some() { "a next step" } else { "no next step" };
        format!("{}/{}, {reason}, {next}", node["activity"].as_str().unwrap(), node["health"].as_str().unwrap())
    }

    /// The reading when this Pi seat's session file opens with session `id` and then holds `rows`.
    fn pi_reading(&self, id: &str, rows: &str) -> String {
        let path = self.root.join("home/.pi/agent/sessions/s.jsonl");
        let header = json!({"type": "session", "version": 3, "id": id, "cwd": self.root.join("ws")});
        write(&path, &format!("{header}\n{rows}"));
        self.reading(json!({"rollout_path": path}))
    }
}

/// One line of a Pi session. The seat was started at midnight.
fn pi_turn(time: &str, role: &str, stop: Value) -> String {
    let turn = json!({"type": "message", "timestamp": format!("2026-01-01T{time}Z"),
        "message": {"role": role, "stopReason": stop, "content": []}});
    format!("{turn}\n")
}

const HEALTHY_WORKING: &str = "working/normal, no reason, no next step";
const HEALTHY_IDLE: &str = "idle/normal, no reason, no next step";
const UNOBSERVED: &str = "unknown/unknown, activity_or_health_not_observed, a next step";

/// Runs every case before failing, so one wrong reading does not hide the others.
fn assert_all(cases: Vec<(String, String, &str)>) {
    let wrong: Vec<_> = cases.iter().filter(|(_, actual, expected)| actual != expected)
        .map(|(case, actual, expected)| format!("{case}: read {actual}, expected {expected}")).collect();
    assert!(wrong.is_empty(), "{} of {} wrong:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
}

#[test]
fn claude_activity_follows_its_record_whatever_the_foreground_command() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::claude(front);
        let pid = seat.pid("outer");
        for (status, expected) in [("busy", "working"), ("idle", "idle"), ("working", "working"), ("waiting", "working"),
            ("shell", "working"), ("compacting", "unknown")] {
            seat.register(&seat.config(), pid, &seat.record(pid, status).to_string());
            cases.push((format!("{front:?} {status}"), seat.activity(json!({})), expected));
        }
        let mut silent = seat.record(pid, "busy");
        silent.as_object_mut().unwrap().remove("status");
        seat.register(&seat.config(), pid, &silent.to_string());
        cases.push((format!("{front:?} no status"), seat.activity(json!({})), "unknown"));
    }
    assert_all(cases);
}

#[test]
fn every_claude_provider_name_reads_the_registry() {
    let mut cases = Vec::new();
    for provider in ["claude", "claude_code", "claude-code"] {
        let seat = Seat::start(provider, "claude", Front::Shell, false);
        let pid = seat.pid("outer");
        seat.register(&seat.config(), pid, &seat.record(pid, "busy").to_string());
        cases.push((provider.to_owned(), seat.activity(json!({})), "working"));
    }
    assert_all(cases);
}

#[test]
fn a_record_without_tmux_is_accepted_by_pid_and_one_naming_another_pane_is_not() {
    let seat = Seat::claude(Front::Shell);
    let pid = seat.pid("outer");
    let mut record = seat.record(pid, "busy");
    record["tmux"] = json!("m55:@0.%99");
    seat.register(&seat.config(), pid, &record.to_string());
    let foreign = seat.activity(json!({}));
    record.as_object_mut().unwrap().remove("tmux");
    seat.register(&seat.config(), pid, &record.to_string());
    assert_all(vec![("another pane".into(), foreign, "unknown"), ("no tmux".into(), seat.activity(json!({})), "working")]);
}

#[test]
fn unreadable_and_malformed_records_are_unknown() {
    let seat = Seat::claude(Front::Shell);
    let pid = seat.pid("outer");
    let mut cases = Vec::new();
    for (case, record) in [("empty", ""), ("truncated", "{\"pid\":"), ("not an object", "[]")] {
        seat.register(&seat.config(), pid, record);
        cases.push((case.to_owned(), seat.activity(json!({})), "unknown"));
    }
    let path = seat.config().join(format!("sessions/{pid}.json"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    cases.push(("unreadable".into(), seat.activity(json!({})), "unknown"));
    assert_all(cases);
}

#[test]
fn records_of_other_or_dead_processes_are_unknown() {
    let seat = Seat::claude(Front::Shell);
    let pid = seat.pid("outer");
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    assert!(!alive(dead), "fixture: the earlier process is gone");
    // An earlier Claude of this same pane left its record behind.
    seat.register(&seat.config(), dead, &seat.record(dead, "busy").to_string());
    let stale = seat.activity(json!({}));
    // This pid's file holds the record of another process.
    seat.register(&seat.config(), pid, &seat.record(dead, "busy").to_string());
    assert_all(vec![("dead process".into(), stale, "unknown"), ("wrong pid".into(), seat.activity(json!({})), "unknown")]);
}

#[test]
fn the_config_directory_comes_from_the_seats_own_registration() {
    let seat = Seat::claude(Front::Shell);
    let pid = seat.pid("outer");
    let custom = seat.root.join("custom");
    let transcript = custom.join(format!("projects/ws/{SESSION}.jsonl"));
    write(&transcript, "{}\n");
    // The default directory holds a record that disagrees, so reading the wrong place shows.
    seat.register(&seat.config(), pid, &seat.record(pid, "idle").to_string());
    seat.register(&custom, pid, &seat.record(pid, "busy").to_string());
    let elsewhere = seat.root.join("elsewhere.jsonl");
    write(&elsewhere, "{}\n");
    assert_all(vec![
        ("captured transcript".into(), seat.activity(json!({"rollout_path": transcript})), "working"),
        ("before capture".into(), seat.activity(json!({"claude_projects_root": custom.join("projects")})), "working"),
        ("transcript outside a projects directory".into(), seat.activity(json!({"rollout_path": elsewhere})), "unknown"),
        ("nothing recorded".into(), seat.activity(json!({})), "idle"),
    ]);
}

#[test]
fn the_outer_claude_decides_before_one_it_started() {
    let mut cases = Vec::new();
    for (front, outer, inner, expected) in [(Front::Shell, "busy", "idle", "working"), (Front::Provider, "idle", "busy", "idle")] {
        let seat = Seat::start("claude", "claude", front, true);
        for (who, status) in [("outer", outer), ("inner", inner)] {
            let pid = seat.pid(who);
            seat.register(&seat.config(), pid, &seat.record(pid, status).to_string());
        }
        cases.push((format!("{front:?} outer {outer}, inner {inner}"), seat.activity(json!({})), expected));
    }
    assert_all(cases);
}

#[test]
fn a_disbelieved_outer_record_falls_through_but_a_broken_one_ends_the_search() {
    let seat = Seat::start("claude", "claude", Front::Shell, true);
    let (outer, inner) = (seat.pid("outer"), seat.pid("inner"));
    seat.register(&seat.config(), inner, &seat.record(inner, "busy").to_string());
    let absent = seat.activity(json!({}));
    let mut record = seat.record(outer, "idle");
    record["tmux"] = json!("m55:@0.%99");
    seat.register(&seat.config(), outer, &record.to_string());
    let foreign = seat.activity(json!({}));
    seat.register(&seat.config(), outer, "{");
    assert_all(vec![("outer absent".into(), absent, "working"), ("outer in another pane".into(), foreign, "working"),
        ("outer broken".into(), seat.activity(json!({})), "unknown")]);
}

#[test]
fn pi_activity_follows_its_latest_turn_whatever_the_foreground_command() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::start("pi", "pi", front, false);
        cases.push((format!("{front:?} no transcript"), seat.activity(json!({})), "unknown"));
        let path = seat.root.join("home/.pi/agent/sessions/s.jsonl");
        let header = json!({"type": "session", "version": 3, "id": SESSION, "cwd": seat.root.join("ws")});
        let turn = |role: &str, stop: Value| json!({"type": "message", "timestamp": "2026-01-01T00:01:00Z",
            "message": {"role": role, "stopReason": stop, "content": []}});
        let mut lines = format!("{header}\n");
        for (case, row, expected) in [("tool call", turn("assistant", json!("toolUse")), "working"),
            ("completed", turn("assistant", json!("stop")), "idle"), ("new prompt", turn("user", Value::Null), "working")] {
            lines += &format!("{row}\n");
            write(&path, &lines);
            cases.push((format!("{front:?} {case}"), seat.activity(json!({"rollout_path": path})), expected));
        }
    }
    assert_all(cases);
}

#[test]
fn other_terminal_providers_have_no_activity_evidence() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::start("fake", "fake", front, false);
        // Not a Claude seat, so a Claude record for its process means nothing.
        let pid = seat.pid("outer");
        seat.register(&seat.config(), pid, &seat.record(pid, "busy").to_string());
        cases.push((format!("{front:?}"), seat.activity(json!({})), "unknown"));
    }
    assert_all(cases);
}

/// Not a test of its own: the pane process of the contract seat lab. Without its operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

#[test]
fn control_a_contract_seat_still_reads_its_native_projection() {
    use contract_tui::{Composer, History, Lab, SEAT, TEAM};
    let lab = Lab::new("m55-contract", Composer::Ready, History::None);
    // The role snapshot a live launch writes for the seat's first instance.
    let prompt = "Worker.".to_owned();
    let role = team_agent::contract_runtime::config::RoleConfig {
        id: team_agent_contract::contract::types::SeatId::new(SEAT).unwrap(),
        provider: team_agent_contract::contract::types::ProviderId::new("codex_tui").unwrap(),
        source: lab.root.join("worker.md"), role: "Worker".into(), model: "first-model".into(), effort: None,
        bypass: false, cli_args: vec![], body: prompt.clone(),
        prompt: team_agent::contract_runtime::prompt::Prompt {
            sha256: team_agent_contract::host::digest(prompt.as_bytes()), text: prompt, sources: vec![] },
    };
    let store = team_agent::contract_runtime::backend::root_for(&lab.cwd.path, &lab.binding.scope);
    std::fs::write(store.join(format!("role-{SEAT}-instance-first.json")), serde_json::to_vec(&role).unwrap()).unwrap();

    let native = team_agent::contract_runtime::framework::project_seat(&lab.cwd.path, TEAM, SEAT).unwrap();
    let args = team_agent::cli::StatusArgs { agent: None, workspace: lab.cwd.path.clone(), detail: false, summary: false,
        json: true, team: Some(TEAM.into()) };
    let team_agent::cli::CmdOutput::Json(status) = team_agent::cli::cmd_status_for_team(&args, Some(TEAM)).unwrap().output
        else { panic!("status --json printed text") };
    let node = &status["nodes"][0];
    for (field, projected) in [("runtime_status", "status"), ("activity", "activity"), ("health", "health")] {
        assert_eq!(node[field], native[projected], "{field}: {node}");
    }
    assert_eq!((&node["runtime_status"], &node["activity"], &node["health"], &node["observation_reason"]),
        (&json!("running"), &json!("idle"), &json!("normal"), &Value::Null), "native evidence stays as it was: {node}");
}

#[test]
fn a_claude_record_that_settles_the_activity_makes_the_health_normal() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::claude(front);
        let pid = seat.pid("outer");
        for (status, expected) in [("busy", HEALTHY_WORKING), ("working", HEALTHY_WORKING), ("waiting", HEALTHY_WORKING),
            ("shell", HEALTHY_WORKING), ("idle", HEALTHY_IDLE)] {
            seat.register(&seat.config(), pid, &seat.record(pid, status).to_string());
            cases.push((format!("{front:?} {status}"), seat.reading(json!({})), expected));
        }
        let mut record = seat.record(pid, "idle");
        record.as_object_mut().unwrap().remove("tmux");
        seat.register(&seat.config(), pid, &record.to_string());
        cases.push((format!("{front:?} no tmux"), seat.reading(json!({})), HEALTHY_IDLE));
    }
    assert_all(cases);
}

#[test]
fn claude_health_is_normal_for_every_provider_name_config_directory_and_nesting() {
    let mut cases = Vec::new();
    for provider in ["claude_code", "claude-code"] {
        let seat = Seat::start(provider, "claude", Front::Shell, false);
        let pid = seat.pid("outer");
        seat.register(&seat.config(), pid, &seat.record(pid, "busy").to_string());
        cases.push((provider.to_owned(), seat.reading(json!({})), HEALTHY_WORKING));
    }
    let seat = Seat::claude(Front::Shell);
    let (pid, custom) = (seat.pid("outer"), seat.root.join("custom"));
    seat.register(&custom, pid, &seat.record(pid, "idle").to_string());
    cases.push(("custom directory".into(), seat.reading(json!({"claude_projects_root": custom.join("projects")})), HEALTHY_IDLE));
    let seat = Seat::start("claude", "claude", Front::Shell, true);
    for (who, status) in [("inner", "busy"), ("outer", "idle")] {
        let pid = seat.pid(who);
        seat.register(&seat.config(), pid, &seat.record(pid, status).to_string());
        cases.push((format!("nested, {who} registered"), seat.reading(json!({})),
            if who == "inner" { HEALTHY_WORKING } else { HEALTHY_IDLE }));
    }
    assert_all(cases);
}

#[test]
fn control_a_claude_record_that_settles_nothing_leaves_activity_and_health_unknown() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::claude(front);
        let pid = seat.pid("outer");
        cases.push((format!("{front:?} no record"), seat.reading(json!({})), UNOBSERVED));
        let altered = |field: &str, value: Option<Value>| {
            let mut record = seat.record(pid, "idle");
            match value {
                Some(value) => record[field] = value,
                None => drop(record.as_object_mut().unwrap().remove(field)),
            }
            record.to_string()
        };
        for (case, record) in [("unrecognized status", altered("status", Some(json!("compacting")))),
            ("no status", altered("status", None)), ("another pane", altered("tmux", Some(json!("m55:@0.%99")))),
            ("another pid", altered("pid", Some(json!(pid + 1)))), ("truncated", "{\"pid\":".to_owned())] {
            seat.register(&seat.config(), pid, &record);
            cases.push((format!("{front:?} {case}"), seat.reading(json!({})), UNOBSERVED));
        }
    }
    assert_all(cases);
}

#[test]
fn a_pi_turn_that_settles_the_activity_makes_the_health_normal() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::start("pi", "pi", front, false);
        let mut rows = String::new();
        for (case, role, stop, expected) in [("tool call", "assistant", json!("toolUse"), HEALTHY_WORKING),
            ("tool result", "toolResult", Value::Null, HEALTHY_WORKING), ("completed", "assistant", json!("stop"), HEALTHY_IDLE),
            ("new prompt", "user", Value::Null, HEALTHY_WORKING)] {
            rows += &pi_turn("00:01:00", role, stop);
            cases.push((format!("{front:?} {case}"), seat.pi_reading(SESSION, &rows), expected));
        }
    }
    assert_all(cases);
}

#[test]
fn control_a_pi_session_that_settles_nothing_leaves_activity_and_health_unknown() {
    let mut cases = Vec::new();
    for front in [Front::Shell, Front::Provider] {
        let seat = Seat::start("pi", "pi", front, false);
        cases.push((format!("{front:?} no session file"), seat.reading(json!({})), UNOBSERVED));
        let done = pi_turn("00:01:00", "assistant", json!("stop"));
        for (case, id, rows) in [("no turn yet", SESSION, String::new()),
            ("another session", "99999999-2222-4333-8444-555555555555", done.clone()),
            ("malformed last row", SESSION, format!("{done}{{\n")), ("truncated last row", SESSION, done.trim_end().to_owned()),
            ("turn from before this start", SESSION, pi_turn("00:00:00", "assistant", json!("stop")).replace("2026", "2025")),
            ("unrecognized ending", SESSION, pi_turn("00:01:00", "assistant", json!("paused")))] {
            cases.push((format!("{front:?} {case}"), seat.pi_reading(id, &rows), UNOBSERVED));
        }
        let directory = json!({"rollout_path": seat.root.join("home")});
        cases.push((format!("{front:?} unreadable"), seat.reading(directory), UNOBSERVED));
    }
    assert_all(cases);
}

#[test]
fn a_running_seat_without_health_evidence_says_so_and_names_the_next_step() {
    let seat = Seat::start("pi", "pi", Front::Shell, false);
    // Its own session is open but holds no turn, so nothing settles activity or health.
    let path = seat.root.join("home/.pi/agent/sessions/s.jsonl");
    let header = json!({"type": "session", "version": 3, "id": SESSION, "cwd": seat.root.join("ws")});
    write(&path, &format!("{header}\n"));
    let node = seat.node(json!({"rollout_path": path}));
    let mut keys: Vec<_> = node.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!((&node["activity"], &node["health"], &node["observation_reason"]),
        (&json!("unknown"), &json!("unknown"), &json!("activity_or_health_not_observed")), "{node}");
    let doctor = format!("team-agent doctor --workspace '{}' --team '{TEAM}' --json; ", text(seat.root.join("ws")));
    assert!(node["next_action"].as_str().unwrap().starts_with(&doctor), "{node}");
    assert_eq!(keys, ["activity", "effort", "health", "model", "name", "next_action", "observation_reason", "provider",
        "runtime_status", "session_name", "tmux_command"], "no new field: {node}");
}
