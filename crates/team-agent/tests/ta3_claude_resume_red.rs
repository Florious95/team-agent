//! #679 (TA-3): a resumed Claude seat is ready without its banner, a message to yourself gives no
//! claim-leader advice, and doctor L6 says when a team was stopped on purpose.
//! Real Claude is covered by the opt-in offline lane `claude_resume`; here Claude is scripted.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{doctor_link, hermetic_guard, run_ta_env, ta_binary, wait_for_or_panic, TaResult, TestWorkspace};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use team_agent::provider::{classify_claude_startup_screen as classify, StartupScreenDecision as Screen};

/// Captured from Claude 2.1.354 after a failed resume (V2 S4, 11:48:46 UTC). The transcript text
/// above the notice is replaced; the notice, input box and footer are as captured.
const LONG: &str = include_str!("fixtures/ta3/claude-2.1.354-resumed-long-80x24.txt");
/// The same, from a second resume at 11:51:50 UTC; the blank rows above the notice are rebuilt.
const NOTICE: &str = include_str!("fixtures/ta3/claude-2.1.354-resumed-notice-80x24.txt");
const BANNER: &str = "Claude Code";
const ON_PURPOSE: &str = "team stopped on purpose";
const API_KEY_DIALOG: &str = " Do you want to use this API key?\n\n ❯ 1. Yes\n   2. No (recommended)\n\n Enter to confirm · Esc to cancel\n";
const BYPASS_DIALOG: &str = " WARNING: Bypass Permissions mode\n\n ❯ 1. No, exit\n   2. Yes, I accept\n\n Enter to confirm · Esc to cancel\n";
const FAKE: [&str; 5] = ["--provider", "fake", "--bypass", "false", "--json"];
const CLAUDE: [&str; 7] = ["--provider", "claude", "--model", "claude-haiku-5-5", "--bypass", "true", "--json"];
const PRESERVE: [&str; 3] = ["--session", "preserve", "--json"];

// ---- 1: the captured screen ----

/// The input box: its top rule, the prompt row and its bottom rule.
fn input_box(screen: &str) -> (usize, Vec<&str>) {
    let lines: Vec<&str> = screen.lines().collect();
    let prompt = lines.iter().rposition(|line| line.trim_end() == "❯").expect("fixture has an empty input box");
    assert!(lines[prompt - 1].starts_with('─') && lines[prompt + 1].starts_with('─'), "fixture: {screen}");
    (prompt - 1, lines)
}

/// The screen with `modal` drawn instead of the input box, and with it drawn below the input box.
fn with_modal(screen: &str, modal: &str) -> [String; 2] {
    let (top, lines) = input_box(screen);
    [format!("{}\n{modal}", lines[..top].join("\n")), format!("{screen}\n{modal}")]
}

#[test]
fn captured_resumed_screens_without_a_banner_are_ready() {
    for screen in [LONG, NOTICE] {
        assert!(!screen.contains(BANNER), "fixture must not show the banner");
        assert_eq!(classify(screen), Screen::Ready, "{screen}");
    }
}

#[test]
fn the_same_screen_with_a_trust_prompt_is_not_ready() {
    for choices in [
        "❯ 1. Yes, I trust this folder\n  2. No, exit",
        "  1. Yes, I trust this folder\n❯ 2. No, exit",
        "❯ No, exit\n  Yes, I trust this folder",
        "  No, exit\n❯ Yes, I trust this folder",
    ] {
        let modal = format!("Quick safety check: Is this a project you created or one you trust?\n{choices}\nEnter to confirm · Esc to cancel\n");
        for screen in [LONG, NOTICE].iter().flat_map(|screen| with_modal(screen, &modal)) {
            assert_eq!(classify(&screen), Screen::AnswerWorkspaceTrust, "{screen}");
        }
    }
}

#[test]
fn the_same_screen_with_a_dialog_is_not_ready() {
    for dialog in [API_KEY_DIALOG, BYPASS_DIALOG] {
        for screen in [LONG, NOTICE].iter().flat_map(|screen| with_modal(screen, dialog)) {
            assert_eq!(classify(&screen), Screen::KeepPolling, "{screen}");
        }
    }
}

/// Neither a half-drawn box nor the banner on its own is an input box.
#[test]
fn the_same_screen_without_an_input_box_is_not_ready() {
    for screen in [LONG, NOTICE] {
        let (top, lines) = input_box(screen);
        for missing in [top..top + 3, top..top + 1, top + 1..top + 2, top + 2..top + 3] {
            let mut rest = lines.clone();
            rest.drain(missing.clone());
            let rest = rest.join("\n");
            assert_ne!(classify(&rest), Screen::Ready, "without rows {missing:?}: {rest}");
            assert_ne!(classify(&format!("{BANNER} v2.1.354\n{rest}")), Screen::Ready, "banner, without {missing:?}: {rest}");
        }
    }
}

// ---- the built CLI on a private tmux server ----

fn everything(out: &TaResult) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

struct Lab {
    ws: TestWorkspace,
    path: String,
}

impl Lab {
    fn new(tag: &str) -> Self {
        Self { ws: TestWorkspace::new(tag).with_owned_caller(), path: std::env::var("PATH").unwrap() }
    }

    fn with_claude(tag: &str) -> Self {
        let mut lab = Self::new(tag);
        let bin = lab.shim();
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("shim.py"), include_str!("support/claude_resume_shim.py")).unwrap();
        fs::write(bin.join("resumed.txt"), LONG).unwrap();
        let claude = bin.join("claude");
        fs::write(&claude, format!("#!/bin/bash\n# macOS python3 re-executes itself and loses argv[0], which names the seat's provider.\nexec -a claude /bin/bash -c 'python3 -I \"$@\"; exit $?' claude '{}' \"$@\"\n", bin.join("shim.py").display())).unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        lab.path = format!("{}:{}", bin.display(), lab.path);
        lab
    }

    fn shim(&self) -> PathBuf {
        self.ws.caller.as_ref().unwrap().root().join("ta3-bin")
    }

    /// From the leader's own terminal.
    fn run(&self, args: &[&str]) -> TaResult {
        let out = run_ta_env(&self.ws, args, &[("PATH", &self.path)]);
        if self.ws.state_json_path().exists() {
            let state = self.ws.read_state();
            if let Some(socket) = state["tmux_socket"].as_str().filter(|path| Path::new(path).exists()) {
                self.ws.register_owned_tmux_socket(Path::new(socket));
            }
        }
        out
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.exit_code, 0, "{args:?}: {}", everything(&out));
        let receipt = out.json();
        assert_ne!(receipt["ok"], false, "{args:?}: {receipt}");
        receipt
    }

    /// A fresh Claude seat, once its process is up and drawn.
    fn start_claude(&self) {
        self.ok(&[&["start", "worker"], &CLAUDE[..]].concat());
        wait_for_or_panic("the scripted Claude", || self.log("launches").len() == 1, Duration::from_secs(10));
    }

    /// From a terminal that is in no team and in no tmux pane.
    fn outside(&self, args: &[&str]) -> TaResult {
        let mut command = Command::new(ta_binary());
        command.env_clear();
        self.ws.tmux_root.configure(&mut command);
        let out = command
            .args(args)
            .current_dir(self.ws.path())
            .env("HOME", self.ws.caller.as_ref().unwrap().home())
            .env("PATH", hermetic_guard::path_with_test_binary(Some(self.path.clone().into())))
            .output()
            .unwrap();
        TaResult {
            argv: args.iter().map(|arg| (*arg).to_string()).collect(),
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn log(&self, name: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.shim().join(name)).unwrap_or_default();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn typed(&self, text: &str) -> usize {
        self.log("turns").iter().filter(|turn| turn.as_str().unwrap().contains(text)).count()
    }

    fn stored(&self, recipient: &str, text: &str) -> usize {
        let page = self.outside(&["inbox", recipient, "-n", "50", "--team", "current", "--json"]).json();
        page["messages"].as_array().unwrap().iter().filter(|message| message["content"] == text).count()
    }

    /// The leader's binding as the running team recorded it.
    fn leader(&self) -> Value {
        let state = self.ws.read_state();
        let team = state["teams"].get("current").unwrap_or(&state);
        let leader = team["leader_receiver"].clone();
        assert!(leader["pane_id"].is_string(), "fixture: the leader is not bound: {state}");
        leader
    }

    fn leader_tmux(&self, args: &[&str]) -> String {
        let leader = self.leader();
        let endpoint = leader["tmux_socket"].as_str().or(leader["tmux_endpoint"].as_str()).expect("leader socket");
        let out = Command::new(hermetic_guard::fixture_tmux_binary()).args(["-S", endpoint]).args(args).output().unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Another process now holds the leader's pane, so the recorded leader is gone.
    fn replace_leader_process(&self) {
        let pane = self.leader()["pane_id"].as_str().unwrap().to_owned();
        self.leader_tmux(&["respawn-pane", "-k", "-t", &pane, "sleep 120"]);
    }
}

// ---- 2: restarts that keep a long session ----

/// `restart` must succeed on a seat whose resumed screen shows no banner. A message that was only
/// stored stays stored, once and untyped; the next message is typed once.
#[track_caller]
fn assert_resume_succeeds(lab: &Lab, restart: &[&str]) {
    let first = lab.log("launches")[0]["session"].clone();
    assert!(first.is_string(), "fixture: the first launch had no session");
    let receipt = lab.ok(restart);
    assert_eq!(receipt["ok"], true, "{receipt}");
    for bad in ["non_composer", "\"blocked\"", "failed_agents\":[{"] {
        assert!(!receipt.to_string().contains(bad), "{bad}: {receipt}");
    }
    let launches = lab.log("launches");
    assert_eq!(launches.len(), 2, "one replacement: {launches:?}");
    assert_eq!(launches[1]["resumed"], first, "the old session was not kept: {launches:?}");

    assert_eq!((lab.stored("worker", "waiting"), lab.typed("waiting")), (1, 0), "after {restart:?}");
    let sent = lab.ok(&["send", "worker", "next task", "--json"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    wait_for_or_panic("the next message", || lab.typed("next task") > 0, Duration::from_secs(10));
    assert_eq!((lab.stored("worker", "next task"), lab.typed("next task")), (1, 1));
    assert_eq!((lab.stored("worker", "waiting"), lab.typed("waiting")), (1, 0), "after the next message");
}

#[test]
fn a_stopped_claude_seat_starts_again_with_its_long_session() {
    let lab = Lab::with_claude("ta3-start");
    lab.start_claude();
    lab.ok(&["stop", "worker", "--json"]);
    let waiting = lab.run(&["send", "worker", "waiting", "--json"]);
    assert_eq!(waiting.json()["status"], "stored", "{}", everything(&waiting));
    assert_resume_succeeds(&lab, &[&["start", "worker"], &PRESERVE[..]].concat());
}

#[test]
fn a_named_restart_keeps_a_long_claude_session() {
    let lab = Lab::with_claude("ta3-named");
    lab.start_claude();
    lab.ok(&["send", "worker", "waiting", "--mailbox", "--json"]);
    assert_resume_succeeds(&lab, &[&["restart", "worker"], &PRESERVE[..]].concat());
}

#[test]
fn a_whole_team_restart_keeps_a_long_claude_session() {
    let lab = Lab::with_claude("ta3-team");
    lab.start_claude();
    lab.ok(&["send", "worker", "waiting", "--mailbox", "--json"]);
    assert_resume_succeeds(&lab, &[&["restart"], &PRESERVE[..]].concat());
}

#[test]
fn a_resumed_seat_that_shows_a_dialog_is_still_reported_as_blocked() {
    let lab = Lab::with_claude("ta3-dialog");
    lab.start_claude();
    fs::write(lab.shim().join("resumed.txt"), &with_modal(LONG, API_KEY_DIALOG)[0]).unwrap();
    lab.ok(&["stop", "worker", "--json"]);
    let out = lab.run(&[&["start", "worker"], &PRESERVE[..]].concat());
    let receipt = out.json();
    assert_eq!((out.exit_code, &receipt["status"]), (1, &json!("partial")), "{receipt}");
    assert!(receipt.to_string().contains("non_composer"), "{receipt}");
    assert!(lab.log("turns").is_empty(), "something answered the dialog");
}

// ---- 3: a message to yourself ----

const RESEND: &str = "explicitly resend";

/// A human receipt names one next step: the specific action, without the generic resend advice.
#[track_caller]
fn assert_only_action(said: &str, action: &str) {
    assert!(said.lines().any(|line| line.starts_with("action: ") && line.contains(action)), "no {action:?}: {said}");
    assert!(!said.contains(RESEND) && !said.contains("Next Action:"), "two different next steps: {said}");
}

#[test]
fn a_message_to_yourself_is_stored_once_and_gives_no_claim_advice() {
    let lab = Lab::new("ta3-self");
    lab.ok(&[&["start", "worker"], &FAKE[..]].concat());
    let pane = lab.leader()["pane_id"].as_str().unwrap().to_owned();
    for (text, tail) in [("note-one", &["--json"][..]), ("note-two", &["--detail", "--json"]), ("note-three", &[])] {
        let out = lab.run(&[&["send", "leader", text, "--team", "current"], tail].concat());
        let said = everything(&out);
        assert_eq!(out.exit_code, 0, "{tail:?}: {said}");
        assert!(!said.contains("claim-leader"), "{tail:?} still advises claim-leader: {said}");
        let lower = said.to_lowercase();
        assert!(lower.contains("inbox") && lower.contains("own terminal"), "{tail:?} does not explain itself: {said}");
        if !tail.is_empty() {
            let receipt = out.json();
            assert_eq!((&receipt["ok"], &receipt["status"]), (&json!(true), &json!("stored")), "{receipt}");
            let error = receipt["delivery_error"].as_str().unwrap_or_default();
            assert!(error.starts_with("leader_identity_self_collision:"), "callers match on this code: {receipt}");
        }
        if tail.is_empty() {
            assert_only_action(&said, "stored in your inbox; this is your own terminal");
        }
        assert_eq!(lab.stored("leader", text), 1, "{tail:?}: {said}");
        let screen = lab.leader_tmux(&["capture-pane", "-p", "-t", &pane]);
        assert!(!screen.contains(text), "typed into the sender's own terminal: {screen}");
    }
}

#[test]
fn a_real_leader_mismatch_still_advises_claim_leader() {
    let lab = Lab::new("ta3-mismatch");
    lab.ok(&[&["start", "worker"], &FAKE[..]].concat());
    lab.replace_leader_process();
    let out = lab.outside(&["send", "leader", "to a lost leader", "--team", "current", "--detail", "--json"]);
    let receipt = out.json();
    let error = receipt["delivery_error"].as_str().unwrap_or_default();
    assert!(error.starts_with("leader_identity_") && !error.contains("self_collision"), "{receipt}");
    assert!(receipt["action"].as_str().unwrap_or_default().contains("team-agent claim-leader"), "{receipt}");
    assert_eq!(lab.stored("leader", "to a lost leader"), 1, "{receipt}");

    let human = everything(&lab.outside(&["send", "leader", "again to a lost leader", "--team", "current"]));
    assert_only_action(&human, "team-agent claim-leader");
    assert_eq!(lab.stored("leader", "again to a lost leader"), 1, "{human}");
}

/// Without a specific action, the generic advice is still the only help a human reader gets.
#[test]
fn a_message_to_a_stopped_member_keeps_the_generic_resend_advice() {
    let lab = Lab::new("ta3-generic");
    lab.ok(&[&["start", "worker"], &FAKE[..]].concat());
    lab.ok(&["stop", "worker", "--json"]);
    let human = everything(&lab.run(&["send", "worker", "for later", "--team", "current"]));
    assert!(human.contains("Next Action: check worker's status") && human.contains(RESEND), "{human}");
    assert!(!human.lines().any(|line| line.starts_with("action: ")), "{human}");
    assert_eq!(lab.stored("worker", "for later"), 1, "{human}");
}

// ---- 4: doctor L6 ----

#[test]
fn doctor_blocks_l6_for_a_team_stopped_on_purpose() {
    let lab = Lab::new("ta3-stopped");
    lab.ok(&[&["start", "worker"], &FAKE[..]].concat());
    lab.ok(&["stop", "--json"]);
    let out = lab.run(&["doctor", "--team", "current", "--json"]);
    let report = out.json();
    assert_eq!((out.exit_code, &report["ok"]), (1, &json!(false)), "{report}");
    let link = doctor_link(&report, "L6");
    assert_eq!((&link["status"], &link["message"]), (&json!("BLOCKED"), &json!(ON_PURPOSE)), "{report}");
    let next = report["next_action"]["argv"].to_string();
    assert!(next.contains("restart") && !next.contains("claim-leader"), "{report}");

    let human = lab.run(&["doctor", "--team", "current"]);
    let line = human.stdout.lines().find(|line| line.contains(" L6 ")).unwrap_or_default();
    assert_eq!(human.exit_code, 1, "{}", everything(&human));
    assert!(line.contains("BLOCKED") && line.contains(ON_PURPOSE), "{}", human.stdout);
}

/// Stopping a team does not hide that this terminal's own record is contradictory.
#[test]
fn doctor_still_fails_l6_for_a_caller_conflict_on_a_stopped_team() {
    let lab = Lab::new("ta3-conflict");
    lab.ok(&[&["start", "worker"], &FAKE[..]].concat());
    let mut leader = lab.leader();
    leader["binding_nonce"] = json!("another-binding");
    lab.ok(&["stop", "--json"]);
    lab.ws.mutate_state(|state| {
        state["teams"]["other"] = json!({"status": "alive", "agents": {}, "leader_receiver": leader, "team_owner": leader});
    });
    let out = lab.run(&["doctor", "--team", "current", "--json"]);
    let report = out.json();
    let link = doctor_link(&report, "L6");
    assert_eq!((out.exit_code, &link["status"]), (1, &json!("FAIL")), "{report}");
    assert!(link["message"].as_str().unwrap().contains("invalid_caller_tuple"), "{report}");
}

#[test]
fn doctor_still_fails_l6_for_a_running_team_whose_leader_is_gone() {
    let lab = Lab::new("ta3-lost");
    lab.ok(&[&["start", "worker"], &FAKE[..]].concat());
    lab.replace_leader_process();
    let out = lab.outside(&["doctor", "--team", "current", "--json"]);
    let report = out.json();
    let link = doctor_link(&report, "L6");
    assert_eq!((out.exit_code, &link["status"]), (1, &json!("FAIL")), "{report}");
    assert!(link["message"].as_str().unwrap().contains("leader unreachable"), "{report}");
    assert!(!report.to_string().contains(ON_PURPOSE), "{report}");
    assert!(report["next_action"]["argv"].to_string().contains("claim-leader"), "{report}");
}
