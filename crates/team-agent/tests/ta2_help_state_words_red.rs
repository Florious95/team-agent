//! #675 (TA-2): `send --help`, the send hint for new Pi seats, and the words for missing, stopped
//! and broken teams. Everything is observed through the built CLI, on real `start` and `stop`.
//! Default `inbox --json` output is pinned byte for byte: this change must not touch it.
//! Isolation: every `Lab` runs the CLI through `with_owned_caller`, whose HermeticTestEnv owns
//! HOME and the caller identity; teams run on tmux servers private to that `Lab`.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/direct_fixture.rs"]
mod direct_fixture;
#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{doctor_link, run_ta, run_ta_env, ta_binary, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const SEND_NOW: &str = "you can send now";
const NOT_STARTED: &str = "team not started";
const ON_PURPOSE: &str = "stopped on purpose";
const EMPTY_INBOX: &str = "{\"messages\":[],\"recipient\":\"leader\"}\n";
const FAKE: [&str; 4] = ["--provider", "fake", "--bypass", "false"];
const PI: [&str; 6] = ["--provider", "pi", "--model", "openai-codex/gpt-6-luna", "--bypass", "false"];

/// A Pi whose terminal really takes a paste and an Enter, announced ready the way the real one is.
const PI_SHIM: &str = r##"#!/bin/sh
set -eu
case "${1:-}" in
  --version) echo 'pi-test-target 1.0.0'; exit 0 ;;
  --list-models) printf 'provider model\nopenai-codex gpt-6-luna\n'; exit 0 ;;
  list) exit 64 ;;
esac
[ -n "${TMUX_PANE:-}" ] || exit 0
seat=$(tmux display-message -p -t "$TMUX_PANE" '#{window_name}')
printf '%s\0' pi "$@" > "$PWD/.role-config-launch/$seat.argv"
"##;

fn says(text: &str, phrase: &str) -> bool {
    text.to_lowercase().contains(phrase)
}

fn everything(out: &TaResult) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Lab {
    ws: TestWorkspace,
    path: String,
}

impl Lab {
    fn new(tag: &str) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        Self { ws, path: std::env::var("PATH").unwrap() }
    }

    fn with_pi(tag: &str) -> Self {
        let mut lab = Self::new(tag);
        let bin = lab.ws.caller.as_ref().unwrap().root().join("ta2-bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(lab.ws.path().join(".role-config-launch")).unwrap();
        lab.ws.register_fixture_lifetime();
        let tty = bin.join("pi-tty-shim.py");
        fs::write(&tty, include_str!("support/pi_tty_shim.py")).unwrap();
        let host = direct_fixture::PI_HOST;
        let (tty, binary) = (tty.display(), ta_binary());
        let exec = format!("exec {host}python3 '{tty}' '{}' \"$PWD\" \"$seat\"\n", binary.display());
        executable(&bin.join("pi"), &format!("{PI_SHIM}{exec}"));
        lab.path = format!("{}:{}", bin.display(), lab.path);
        lab
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let out = run_ta_env(&self.ws, args, &[("PATH", &self.path)]);
        if self.ws.state_json_path().exists() {
            if let Some(socket) = self.socket() {
                self.ws.register_owned_tmux_socket(Path::new(&socket));
            }
        }
        out
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> TaResult {
        let out = self.run(args);
        assert_eq!(out.exit_code, 0, "{args:?}: {}", everything(&out));
        out
    }

    #[track_caller]
    fn started(&self, agent: &str, flags: &[&str], tail: &[&str]) -> TaResult {
        self.ok(&[&["start", agent], flags, tail].concat())
    }

    /// The team's own private server, once it exists.
    fn socket(&self) -> Option<String> {
        let state = self.ws.read_state();
        state["tmux_socket"].as_str().filter(|path| Path::new(path).exists()).map(str::to_owned)
    }
}

/// Every string in `value` that carries the send hint, with the object that directly holds it.
fn hints<'a>(value: &'a Value, holder: &'a Value, found: &mut Vec<(&'a str, &'a Value)>) {
    match value {
        Value::String(text) if says(text, SEND_NOW) => found.push((text, holder)),
        Value::Array(items) => items.iter().for_each(|item| hints(item, holder, found)),
        Value::Object(fields) => fields.values().for_each(|field| hints(field, value, found)),
        _ => {}
    }
}

// ---- T4: send --help ----

#[test]
fn send_help_usage_line_lists_task_and_report_status() {
    let lab = Lab::new("ta2-usage");
    let help = lab.ok(&["send", "--help"]).stdout;
    let usage = help.lines().find(|line| line.starts_with("Usage: team-agent send")).expect("usage line");
    for flag in ["--task", "--report-status"] {
        assert!(usage.contains(flag), "{flag} is missing from: {usage}");
    }
    for kept in ["--file PATH", "--stdin", "--workspace", "--team", "--mailbox", "--bare", "--detail", "--json"] {
        assert!(usage.contains(kept), "{kept} was lost from: {usage}");
    }
}

/// The example is executed exactly as printed, so indentation or an unquoted delimiter fails here.
#[test]
fn send_help_heredoc_example_runs_as_printed_and_keeps_its_backticks() {
    let lab = Lab::new("ta2-heredoc");
    let help = lab.ok(&["send", "--help"]).stdout;
    let lines: Vec<&str> = help.lines().collect();
    let first = lines.iter().position(|line| line.contains("--stdin") && line.contains("<<'EOF'"))
        .unwrap_or_else(|| panic!("no --stdin example with a quoted heredoc delimiter: {help}"));
    let last = first + lines[first..].iter().position(|line| *line == "EOF")
        .unwrap_or_else(|| panic!("the heredoc has no closing EOF line of its own: {help}"));
    let body: String = lines[first + 1..last].iter().map(|line| format!("{line}\n")).collect();
    assert!(body.matches('`').count() >= 2, "the example shows no backticks: {body:?}");

    let words: Vec<&str> = lines[first].split_whitespace().collect();
    let after = |word: &str| words.iter().position(|w| *w == word).map(|at| words[at + 1]);
    let recipient = after("send").expect("recipient");
    let team = after("--team").unwrap_or("current");
    lab.started(recipient, &FAKE, &["--team", team, "--json"]);

    // The pane driver runs any program named team-agent; this one is the pasted example.
    let paste = lab.ws.caller.as_ref().unwrap().root().join("paste");
    fs::create_dir_all(&paste).unwrap();
    let script = paste.join("team-agent");
    executable(&script, &format!("#!/bin/bash\n{}\n", lines[first..=last].join("\n")));
    let mut command = Command::new(&script);
    command.current_dir(lab.ws.path());
    lab.ws.caller.as_ref().unwrap().configure_command(&mut command);
    lab.ws.tmux_root.configure(&mut command);
    let sent = command.output().unwrap();
    assert!(sent.status.success(), "the printed example failed: {sent:?}");

    let inbox = lab.ok(&["inbox", recipient, "--team", team, "--json"]).json();
    let messages = inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{inbox}");
    assert_eq!(messages[0]["content"], json!(body), "the example's text changed on the way");
}

// ---- T5: whether a new Pi seat can take a message ----

/// The hint appears beside an unchanged readiness, and it is true: the very next send is submitted.
#[test]
fn a_new_pi_seat_is_told_to_send_now_and_the_send_works() {
    let lab = Lab::with_pi("ta2-pi-new");
    let receipt = lab.started("w1", &PI, &["--json"]).json();
    assert_eq!(receipt["ok"], true, "{receipt}");
    let readiness = &receipt["steps"][0]["readiness"];
    assert_eq!(readiness["state"], "unverified", "tool loading is still unverified: {receipt}");
    assert_eq!(readiness["ready"], false, "{receipt}");
    assert!(says(&receipt.to_string(), SEND_NOW), "no send hint: {receipt}");

    let sent = lab.ok(&["send", "w1", "First task", "--json"]).json();
    assert_eq!(sent["status"], "sent", "the hint was not true: {sent}");
}

#[test]
fn a_pi_seat_joining_a_running_team_gets_the_hint_in_both_output_forms() {
    let lab = Lab::with_pi("ta2-pi-join");
    lab.started("lead-in", &FAKE, &["--json"]);
    let machine = lab.started("w1", &PI, &["--json"]);
    assert!(says(&machine.stdout, SEND_NOW), "--json: {}", machine.stdout);
    let human = lab.started("w2", &PI, &[]);
    assert!(says(&human.stdout, SEND_NOW), "human: {}", human.stdout);
}

#[test]
fn a_stopped_pi_seat_that_is_started_again_gets_the_hint() {
    let lab = Lab::with_pi("ta2-pi-again");
    lab.started("w1", &PI, &["--json"]);
    let stop = lab.ok(&["stop", "w1", "--json"]);
    assert!(!says(&stop.stdout, SEND_NOW), "a stop invites a send: {}", stop.stdout);
    let again = lab.ok(&["start", "w1", "--json"]);
    assert!(says(&again.stdout, SEND_NOW), "{}", again.stdout);
}

#[test]
fn other_providers_previews_and_failed_starts_are_not_told_to_send_now() {
    let lab = Lab::with_pi("ta2-pi-not");
    let preview = lab.started("w1", &PI, &["--dry-run", "--json"]);
    let machine = lab.started("f1", &FAKE, &["--json"]);
    let human = lab.started("f2", &FAKE, &[]);
    // This terminal stand-in cannot complete the relay's RPC handshake, so the start is refused.
    let args = [&["start", "r1"][..], &PI, &["--cli-args", r#"["--mode","rpc"]"#, "--json"]].concat();
    let failed = run_ta_env(&lab.ws, &args, &[("PATH", &lab.path), ("TEAM_AGENT_PI_RPC_RELAY", "1")]);
    assert_ne!(failed.exit_code, 0, "fixture: {}", failed.stdout);
    for (case, out) in [("dry run", preview), ("fake", machine), ("fake, human", human), ("failed Pi", failed)] {
        assert!(!says(&everything(&out), SEND_NOW), "{case}: {}", everything(&out));
    }
}

/// In one receipt for several seats, the hint must be readable as belonging to the Pi seat only.
#[test]
fn a_mixed_team_start_gives_the_hint_to_its_pi_seat_only() {
    let lab = Lab::with_pi("ta2-pi-mixed");
    lab.started("plainseat", &FAKE, &["--json"]);
    lab.started("piseat", &PI, &["--json"]);
    lab.ok(&["stop", "--json"]);
    let receipt = lab.ok(&["start", "--json"]).json();
    let mut found = Vec::new();
    hints(&receipt, &receipt, &mut found);
    assert!(!found.is_empty(), "no send hint: {receipt}");
    for (text, holder) in found {
        let owner = if text.contains("piseat") { text.to_owned() } else { holder.to_string() };
        assert!(owner.contains("piseat") && !owner.contains("plainseat"), "whose hint is {text:?}? {receipt}");
    }
}

// ---- T6: missing, stopped, empty and broken teams ----

#[test]
fn default_inbox_json_is_unchanged_for_missing_empty_and_stopped_teams() {
    let lab = Lab::new("ta2-inbox");
    let read = |team: &str| lab.ok(&["inbox", "leader", "--team", team, "--json"]).stdout;
    assert_eq!(read("ghost"), EMPTY_INBOX, "no runtime state");
    lab.started("worker", &FAKE, &["--json"]);
    assert_eq!(read("ghost"), EMPTY_INBOX, "missing team");
    assert!(!lab.ws.path().join(".team/inbox/ghost").exists(), "reading created a mailbox");
    assert_eq!(read("current"), EMPTY_INBOX, "empty team");

    lab.ok(&["send", "worker", "hello", "--mailbox", "--json"]);
    let page = lab.ok(&["inbox", "worker", "--team", "current", "--json"]).json();
    let keys: Vec<&String> = page.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["messages", "recipient"], "{page}");
    assert_eq!(page["messages"][0]["content"], "hello", "{page}");

    lab.ok(&["stop", "--json"]);
    assert_eq!(read("current"), EMPTY_INBOX, "stopped team");
}

#[track_caller]
fn assert_ghost_not_started(lab: &Lab) {
    for tail in [&["--json"][..], &[]] {
        let out = lab.run(&[&["locate", "--team", "ghost"], tail].concat());
        let text = everything(&out);
        assert_ne!(out.exit_code, 0, "{tail:?}: {text}");
        assert!(says(&text, NOT_STARTED) && text.contains("ghost"), "{tail:?}: {text}");
        for blame in ["usage error", "command arguments", "locate --help", "No such file"] {
            assert!(!text.contains(blame), "{tail:?} still says {blame:?}: {text}");
        }
    }
}

#[test]
fn locate_says_a_missing_team_is_not_started_beside_a_running_one() {
    let lab = Lab::new("ta2-locate");
    lab.started("worker", &FAKE, &["--json"]);
    assert_ghost_not_started(&lab);
}

#[test]
fn locate_says_a_missing_team_is_not_started_before_any_team_exists() {
    let lab = Lab::new("ta2-locate-none");
    assert_ghost_not_started(&lab);
    assert!(!lab.ws.path().join(".team/runtime").exists(), "locate wrote runtime state");
}

#[test]
fn locate_keeps_not_started_for_missing_teams_only() {
    let lab = Lab::new("ta2-locate-not");
    lab.started("worker", &FAKE, &["--json"]);
    let running = lab.ok(&["locate", "--team", "current", "--json"]);
    assert!(!says(&running.stdout, NOT_STARTED), "running: {}", running.stdout);
    lab.ok(&["stop", "--json"]);
    let stopped = lab.ok(&["locate", "--team", "current", "--json"]);
    assert!(!says(&stopped.stdout, NOT_STARTED), "stopped: {}", stopped.stdout);

    let wrong = lab.run(&["locate", "--no-such-flag", "--json"]);
    assert_eq!(wrong.exit_code, 2, "{}", everything(&wrong));
    assert!(!says(&everything(&wrong), NOT_STARTED), "wrong flag: {}", everything(&wrong));

    let twin = json!({"team_name": "twin", "status": "alive", "agents": {"worker": {}}});
    let twins = json!({"active_team_key": "a", "teams": {"a": twin, "b": twin}});
    fs::write(lab.ws.state_json_path(), twins.to_string()).unwrap();
    let ambiguous = run_ta(&lab.ws, &["locate", "--team", "twin", "--json"]);
    assert_ne!(ambiguous.exit_code, 0, "{}", ambiguous.stdout);
    assert!(!says(&everything(&ambiguous), NOT_STARTED), "two matches: {}", everything(&ambiguous));

    fs::write(lab.ws.state_json_path(), "{ damaged").unwrap();
    let damaged = run_ta(&lab.ws, &["locate", "--team", "current", "--json"]);
    assert_ne!(damaged.exit_code, 0, "{}", damaged.stdout);
    assert!(!says(&everything(&damaged), NOT_STARTED), "damaged state: {}", everything(&damaged));
}

#[test]
fn doctor_says_a_stopped_team_was_stopped_on_purpose_until_it_starts_again() {
    let lab = Lab::new("ta2-doctor-stop");
    lab.started("worker", &FAKE, &["--json"]);
    lab.ok(&["stop", "--json"]);
    for tail in [&["--json"][..], &[]] {
        let text = everything(&lab.run(&[&["doctor", "--team", "current"], tail].concat()));
        assert!(says(&text, ON_PURPOSE), "{tail:?}: {text}");
        assert!(!text.contains("host unreachable"), "{tail:?} still reads as a breakdown: {text}");
    }
    let ghost = everything(&lab.run(&["doctor", "--team", "ghost", "--json"]));
    assert!(!says(&ghost, ON_PURPOSE), "missing team: {ghost}");

    lab.ok(&["start", "--json"]);
    let running = lab.ok(&["doctor", "--team", "current", "--json"]);
    assert_eq!(running.json()["ok"], true, "{}", running.stdout);
    assert!(!says(&running.stdout, ON_PURPOSE), "running: {}", running.stdout);
}

/// One member was stopped by the user, but the other one's terminal died: that team is broken.
#[test]
fn doctor_still_reports_a_crashed_team_as_broken() {
    let lab = Lab::new("ta2-doctor-crash");
    lab.started("worker", &FAKE, &["--json"]);
    lab.started("peer", &FAKE, &["--json"]);
    lab.ok(&["stop", "worker", "--json"]);
    let socket = lab.socket().expect("team server");
    let killed = Command::new("tmux").args(["-S", &socket, "kill-server"]).status().unwrap();
    assert!(killed.success(), "fixture: could not kill {socket}");

    let out = lab.run(&["doctor", "--team", "current", "--json"]);
    let report = out.json();
    assert_eq!((out.exit_code, &report["ok"]), (1, &json!(false)), "{report}");
    assert!(report["links"].as_array().unwrap().iter().any(|link| link["status"] == "FAIL"), "{report}");
    assert!(!says(&out.stdout, ON_PURPOSE), "a crash was called deliberate: {report}");
}

/// The two teams share one tmux server, so the stopped team's host still answers.
#[test]
fn doctor_says_a_stopped_team_was_stopped_on_purpose_beside_a_running_one() {
    let lab = Lab::new("ta2-doctor-sibling");
    lab.started("worker", &FAKE, &["--team", "resting", "--json"]);
    lab.started("peer", &FAKE, &["--team", "busy", "--json"]);
    let verdict = |out: &TaResult| {
        let report = out.json();
        let links: Vec<Value> = report["links"].as_array().unwrap().iter().map(|link| json!([link["id"], link["status"]])).collect();
        (out.exit_code, report["ok"].clone(), links)
    };
    let busy = verdict(&lab.run(&["doctor", "--team", "busy", "--json"]));
    lab.ok(&["stop", "--team", "resting", "--json"]);
    let socket = lab.ws.read_state()["teams"]["busy"]["tmux_socket"].as_str().map(str::to_owned)
        .or_else(|| lab.socket()).expect("team server");
    let host = Command::new("tmux").args(["-S", &socket, "list-panes", "-a"]).output().unwrap();
    assert!(host.status.success(), "fixture: the shared host must still answer: {host:?}");

    let out = lab.run(&["doctor", "--team", "resting", "--json"]);
    let report = out.json();
    assert_eq!((out.exit_code, &report["ok"]), (1, &json!(false)), "{report}");
    let l2 = doctor_link(&report, "L2");
    assert_eq!((&l2["status"], &l2["message"]), (&json!("FAIL"), &json!("team stopped on purpose")), "{report}");
    for id in ["L5", "L6"] {
        let link = doctor_link(&report, id);
        assert_eq!(link["status"], "BLOCKED", "{id}: {report}");
        assert!(says(link["message"].as_str().unwrap(), ON_PURPOSE), "{id}: {report}");
    }
    let argv = report["next_action"]["argv"].to_string();
    assert!(argv.contains("restart") && argv.contains("resting") && !argv.contains("busy"), "{report}");
    assert!(!argv.contains("claim-leader"), "{report}");

    let human = lab.run(&["doctor", "--team", "resting"]);
    assert_eq!(human.exit_code, 1, "{}", everything(&human));
    let line = human.stdout.lines().find(|line| line.contains(" L2 ")).unwrap_or_default();
    assert!(line.contains("FAIL") && says(line, ON_PURPOSE), "{}", human.stdout);
    assert!(human.stdout.lines().any(|line| line.starts_with("fix:") && line.contains("restart")), "{}", human.stdout);

    let after = lab.run(&["doctor", "--team", "busy", "--json"]);
    assert_eq!(verdict(&after), busy, "stopping one team changed the other's diagnosis: {}", after.stdout);
    assert!(!says(&after.stdout, ON_PURPOSE), "{}", after.stdout);
}

/// An RPC leader has a host process instead of a terminal. The caller's own contradictory record
/// is still reported first, for a running and for a stopped team.
#[test]
fn doctor_fails_l6_for_a_caller_conflict_when_the_leader_is_rpc() {
    let lab = Lab::new("ta2-doctor-rpc");
    lab.started("worker", &FAKE, &["--json"]);
    let state = lab.ws.read_state();
    let team = state["teams"].get("current").unwrap_or(&state);
    let (leader, owner) = (team["leader_receiver"].clone(), team["team_owner"].clone());
    assert!(leader["pane_id"].is_string(), "fixture: the leader is not bound: {state}");
    let mut ended = Command::new("true").spawn().unwrap();
    ended.wait().unwrap();
    let rpc = json!({"provider": "pi", "status": "attached", "mode": "structured", "transport_kind": "structured",
        "host": "process", "host_pid": ended.id(), "host_birth": "ended", "pi_rpc_team": "current",
        "workspace": lab.ws.path(), "owner_epoch": leader["owner_epoch"]});
    let mut contradictory = leader.clone();
    contradictory["binding_nonce"] = json!("another-binding");
    for stopped in [false, true] {
        if stopped {
            // Only the terminal that owns the team can stop it.
            lab.ws.mutate_state(|state| {
                state["teams"].as_object_mut().unwrap().remove("other");
                state["teams"]["current"]["leader_receiver"] = leader.clone();
                state["teams"]["current"]["team_owner"] = owner.clone();
            });
            lab.ok(&["stop", "--json"]);
        }
        lab.ws.mutate_state(|state| {
            let team = &mut state["teams"]["current"];
            team["leader_receiver"] = rpc.clone();
            team["team_owner"] = rpc.clone();
        });
        let plain = lab.run(&["doctor", "--team", "current", "--json"]).json();
        let link = doctor_link(&plain, "L6");
        assert_eq!(link["status"], if stopped { "BLOCKED" } else { "FAIL" }, "control: {plain}");
        assert!(!link["message"].as_str().unwrap().contains("invalid_caller_tuple"), "control: {plain}");

        lab.ws.mutate_state(|state| {
            state["teams"]["other"] = json!({"status": "alive", "agents": {}, "leader_receiver": contradictory, "team_owner": contradictory});
        });
        let out = lab.run(&["doctor", "--team", "current", "--json"]);
        let report = out.json();
        let link = doctor_link(&report, "L6");
        assert_eq!((out.exit_code, &link["status"]), (1, &json!("FAIL")), "stopped {stopped}: {report}");
        assert!(link["message"].as_str().unwrap().contains("invalid_caller_tuple"), "stopped {stopped}: {report}");
    }
}
