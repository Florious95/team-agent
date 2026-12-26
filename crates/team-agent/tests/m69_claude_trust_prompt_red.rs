#![cfg(unix)]
//! Claude Code 2.1.354 asks "Trust this folder?" instead of the older question (wiki
//! backend:providers/a-new-workers-folder-trust-and-update-screens-are-answered-only-while-they-are-the-live-screen).
//! Startup screens are scripted through the public transport seam. Named sends use a recording
//! tmux; raw sends use a private real tmux server and a receiver that records every Enter.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/proc_guard.rs"]
mod proc_guard;
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use team_agent::model::enums::{PaneLiveness, Provider};
use team_agent::provider::{
    classify_claude_startup_screen, claude_handle_startup_prompts_with, get_adapter,
    StartupPromptOutcome, StartupScreenDecision,
};
use team_agent::transport::{
    BackendKind, CaptureRange, CapturedText, Key, PaneField, PaneId, PaneInfo, SessionName,
    SpawnResult, Target, Transport, TransportError, WindowName,
};
use temp_workspace::TempWorkspace;

const OLD: &str = "Quick safety check: Is this a project you created or one you trust?";
const NEW: &str = "Trust this folder?";
const YES: &str = "Yes, I trust this folder";
const NO: &str = "No, exit";
const FOOTER: &str = "\n\nenter to confirm · esc to cancel";

/// Choice rows in screen order; the selected one carries the glyph.
fn menu(rows: [&str; 2], selected: &str, glyph: char) -> String {
    rows.map(|row| {
        let mark = if row == selected { glyph } else { ' ' };
        format!("{mark} {row}")
    })
    .join("\n")
}

/// The captured 2.1.354 layout: a rule, the question, the path, a notice, then the choices.
fn screen(question: &str, choices: &str) -> String {
    format!(
        "{}\n {question}\n\n /private/tmp/project\n\n Files here can run code without asking. Learn more\n\n{choices}",
        "─".repeat(100)
    )
}

/// Claude 2.1.354 lists No first.
fn current(selected: &str) -> String {
    screen(NEW, &menu([NO, YES], selected, '❯')) + FOOTER
}

fn numbered_old(selected: &str) -> String {
    let rows = ["1. Yes, I trust this folder", "2. No, exit"];
    let selected = rows
        .into_iter()
        .find(|row| row.ends_with(selected))
        .unwrap();
    screen(OLD, &menu(rows, selected, '❯')) + "\n\nEnter to confirm · Esc to cancel"
}

fn ready() -> String {
    let rule = "─".repeat(40);
    format!("Claude Code\n\n{rule}\n❯ \n{rule}")
}

struct Screens {
    left: Mutex<Vec<String>>,
    sent: Mutex<Vec<Vec<Key>>>,
}

impl Transport for Screens {
    fn kind(&self) -> BackendKind {
        BackendKind::Tmux
    }
    fn spawn_first(
        &self,
        _: &SessionName,
        _: &WindowName,
        _: &[String],
        _: &Path,
        _: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        unimplemented!("startup prompts never spawn")
    }
    fn spawn_into(
        &self,
        _: &SessionName,
        _: &WindowName,
        _: &[String],
        _: &Path,
        _: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        unimplemented!("startup prompts never spawn")
    }
    fn send_keys(&self, _: &Target, keys: &[Key]) -> Result<(), TransportError> {
        self.sent.lock().unwrap().push(keys.to_vec());
        Ok(())
    }
    fn capture(&self, _: &Target, range: CaptureRange) -> Result<CapturedText, TransportError> {
        let mut left = self.left.lock().unwrap();
        let text = if left.is_empty() {
            String::new()
        } else {
            left.remove(0)
        };
        Ok(CapturedText { text, range })
    }
    fn query(&self, _: &Target, _: PaneField) -> Result<Option<String>, TransportError> {
        Ok(None)
    }
    fn liveness(&self, _: &PaneId) -> Result<PaneLiveness, TransportError> {
        Ok(PaneLiveness::Live)
    }
    fn list_targets(&self) -> Result<Vec<PaneInfo>, TransportError> {
        Ok(Vec::new())
    }
    fn has_session(&self, _: &SessionName) -> Result<bool, TransportError> {
        Ok(true)
    }
    fn list_windows(&self, _: &SessionName) -> Result<Vec<WindowName>, TransportError> {
        Ok(Vec::new())
    }
    fn kill_session(&self, _: &SessionName) -> Result<(), TransportError> {
        unimplemented!("startup prompts never kill")
    }
    fn kill_window(&self, _: &Target) -> Result<(), TransportError> {
        unimplemented!("startup prompts never kill")
    }
}

type Seen = (Vec<Vec<Key>>, Vec<(String, String)>);

fn drive(
    screens: &[String],
    handle: impl Fn(&Screens, &Target, usize) -> StartupPromptOutcome,
) -> Seen {
    let transport = Screens {
        left: Mutex::new(screens.to_vec()),
        sent: Mutex::new(Vec::new()),
    };
    let target = Target::Pane(PaneId::new("%1"));
    let outcome = handle(&transport, &target, screens.len());
    assert_eq!(outcome.capture_error, None);
    let handled = outcome.handled.into_iter().map(|p| (p.prompt, p.action));
    (transport.sent.into_inner().unwrap(), handled.collect())
}

fn worker(provider: Provider, screens: &[String]) -> Seen {
    drive(screens, |transport, target, checks| {
        get_adapter(provider).handle_startup_prompts_outcome(transport, target, checks, 0.0)
    })
}

fn leader(screens: &[String]) -> Seen {
    drive(screens, |transport, target, checks| {
        claude_handle_startup_prompts_with(transport, target, checks, 0.0, false)
    })
}

fn answered(keys: &[Key], action: &str) -> Seen {
    let handled = ("claude_workspace_trust".to_string(), action.to_string());
    (vec![keys.to_vec()], vec![handled])
}

/// Neither a worker nor a leader may touch this screen.
#[track_caller]
fn assert_untouched(screen: &str) {
    assert_ne!(
        classify_claude_startup_screen(screen),
        StartupScreenDecision::AnswerWorkspaceTrust,
        "{screen}"
    );
    let screens = [screen.to_string()];
    assert_eq!(
        worker(Provider::Claude, &screens),
        Seen::default(),
        "worker:\n{screen}"
    );
    assert_eq!(leader(&screens), Seen::default(), "leader:\n{screen}");
}

// ── The live dialog ─────────────────────────────────────────────────────────────────────

fn assert_recognised_in_every_layout(question: &str) {
    let numbered = ["1. Yes, I trust this folder", "2. No, exit"];
    for rows in [[NO, YES], [YES, NO], numbered] {
        for selected in rows {
            for glyph in ['❯', '>'] {
                for footer in ["", FOOTER, "\nenter to confirm · esc\nto cancel"] {
                    let screen = screen(question, &menu(rows, selected, glyph)) + footer;
                    assert_eq!(
                        classify_claude_startup_screen(&screen),
                        StartupScreenDecision::AnswerWorkspaceTrust,
                        "{screen}"
                    );
                }
            }
        }
    }
}

#[test]
fn m69_new_question_is_recognised_in_every_layout_without_needing_a_footer() {
    assert_recognised_in_every_layout(NEW);
}

#[test]
fn m69_old_question_is_still_recognised_in_every_layout() {
    assert_recognised_in_every_layout(OLD);
}

fn assert_worker_answers(question: &str) {
    for provider in [Provider::Claude, Provider::ClaudeCode] {
        for (rows, selected, keys, action) in [
            ([NO, YES], YES, vec![Key::Enter], "sent_enter"),
            ([YES, NO], YES, vec![Key::Enter], "sent_enter"),
            ([NO, YES], NO, vec![Key::Down, Key::Enter], "selected_trust"),
            ([YES, NO], NO, vec![Key::Up, Key::Enter], "selected_trust"),
        ] {
            let trust = screen(question, &menu(rows, selected, '❯')) + FOOTER;
            assert_eq!(
                worker(provider, &[trust.clone(), ready()]),
                answered(&keys, action),
                "{provider:?}\n{trust}"
            );
        }
    }
}

#[test]
fn m69_worker_confirms_yes_and_moves_no_to_yes_on_the_new_screen() {
    assert_worker_answers(NEW);
}

#[test]
fn m69_worker_still_answers_the_old_question() {
    assert_worker_answers(OLD);
}

#[test]
fn m69_leader_confirms_a_selected_yes_on_the_new_screen() {
    assert_eq!(
        leader(&[current(YES), ready()]),
        answered(&[Key::Enter], "sent_enter")
    );
}

#[test]
fn m69_leader_waits_on_no_and_confirms_once_the_user_moves_to_yes() {
    let screens = [current(NO), current(NO), current(YES), ready()];
    assert_eq!(leader(&screens), answered(&[Key::Enter], "sent_enter"));
}

#[test]
fn m69_leader_never_overrides_a_selected_no() {
    for trust in [current(NO), numbered_old(NO)] {
        assert_eq!(leader(&[trust.clone(), trust]), Seen::default());
    }
}

#[test]
fn m69_leader_still_confirms_yes_on_the_old_question() {
    assert_eq!(
        leader(&[numbered_old(YES), ready()]),
        answered(&[Key::Enter], "sent_enter")
    );
}

#[test]
fn m69_new_dialog_below_an_old_composer_is_live() {
    let screen = format!("{}\n{}", ready(), current(YES));
    assert_eq!(
        worker(Provider::Claude, &[screen, ready()]),
        answered(&[Key::Enter], "sent_enter")
    );
}

/// An earlier dialog in the scrollback must not decide which choice is selected.
#[test]
fn m69_selection_is_read_below_the_last_question_only() {
    for (earlier, latest, keys, action) in [
        (
            numbered_old(NO),
            current(YES),
            vec![Key::Enter],
            "sent_enter",
        ),
        (
            numbered_old(YES),
            current(NO),
            vec![Key::Down, Key::Enter],
            "selected_trust",
        ),
        (current(NO), current(YES), vec![Key::Enter], "sent_enter"),
        (
            current(YES),
            numbered_old(NO),
            vec![Key::Up, Key::Enter],
            "selected_trust",
        ),
    ] {
        let screen = format!("{earlier}\n{latest}");
        assert_eq!(
            worker(Provider::Claude, &[screen.clone(), ready()]),
            answered(&keys, action),
            "{screen}"
        );
    }
}

// ── Screens that must get no key ────────────────────────────────────────────────────────

#[test]
fn m69_near_miss_questions_get_no_key() {
    for question in [
        "Do you trust this folder?",
        "Trust this folder? Learn more",
        "Claude asks: Trust this folder?",
        "Trust this folder",
        "Allow this command?",
    ] {
        for selected in [YES, NO] {
            assert_untouched(&(screen(question, &menu([NO, YES], selected, '❯')) + FOOTER));
        }
    }
}

#[test]
fn m69_new_question_without_exactly_one_selected_trust_choice_gets_no_key() {
    for choices in [
        "  No, exit\n  Yes, I trust this folder",
        "❯ No, exit\n❯ Yes, I trust this folder",
        "> 1. Yes, I trust this folder\n❯ 2. No, exit",
        "  No, exit\n  Yes, I trust this folder\n❯ Learn more",
        "❯ Yes, I trust this folder",
        "❯ No, exit",
        "",
    ] {
        assert_untouched(&(screen(NEW, choices) + FOOTER));
    }
}

#[test]
fn m69_old_question_with_two_selected_rows_gets_no_key() {
    for choices in [
        "❯ No, exit\n❯ Yes, I trust this folder",
        "❯ 1. Yes, I trust this folder\n> 2. No, exit",
    ] {
        assert_untouched(&screen(OLD, choices));
    }
}

/// Menus Claude may show after trust was answered, while the answered dialog is in scrollback.
const LATER_MENUS: [&str; 4] = [
    "Bypass Permissions mode\n❯ 1. No, exit\n  2. Yes, I accept",
    "Bypass Permissions mode\n❯ No, exit\n  Yes, I accept",
    "Allow this command?\n❯ 1. Yes\n  2. No",
    "Allow this command?\n  No, exit\n❯ Yes, I trust this folder",
];

#[test]
fn m69_answered_old_dialog_above_another_menu_gets_no_key() {
    for later in LATER_MENUS {
        for stale in [numbered_old(YES), numbered_old(NO)] {
            assert_untouched(&format!("{stale}\n\n{later}{FOOTER}"));
        }
    }
}

#[test]
fn m69_answered_new_dialog_above_another_menu_gets_no_key() {
    for later in LATER_MENUS {
        for stale in [current(YES), current(NO)] {
            assert_untouched(&format!("{stale}\n\n{later}{FOOTER}"));
        }
    }
}

/// A repaint can show the question before its choices; older choices do not belong to it.
#[test]
fn m69_choices_above_the_last_question_do_not_count() {
    assert_untouched(&format!("{}\n{}", numbered_old(YES), screen(NEW, "")));
}

#[test]
fn m69_trust_dialog_above_a_ready_composer_is_stale() {
    for trust in [
        current(YES),
        current(NO),
        numbered_old(YES),
        numbered_old(NO),
    ] {
        let screen = format!("{trust}\n{}", ready());
        assert_eq!(
            classify_claude_startup_screen(&screen),
            StartupScreenDecision::Ready,
            "{screen}"
        );
        assert_untouched(&screen);
    }
}

#[test]
fn m69_other_providers_do_not_answer_the_new_claude_screen() {
    for provider in [
        Provider::Codex,
        Provider::Copilot,
        Provider::Pi,
        Provider::Grok,
        Provider::Agy,
    ] {
        for selected in [YES, NO] {
            assert_eq!(
                worker(provider, &[current(selected)]),
                Seen::default(),
                "{provider:?}"
            );
        }
    }
}

#[test]
fn m69_codex_still_answers_its_own_similar_question() {
    let (keys, handled) = worker(
        Provider::Codex,
        &[
            "Do you trust this folder?\n› 1. Yes, continue\n  2. No, quit".into(),
            "OpenAI Codex\n› ".into(),
        ],
    );
    assert_eq!(keys, [[Key::Enter]]);
    assert_eq!(
        handled,
        [("codex_workspace_trust".into(), "sent_enter".into())]
    );
}

// ── Sends never answer trust ────────────────────────────────────────────────────────────

const RECORDING_TMUX: &str = r#"#!/usr/bin/env python3
import os, pathlib, sys
root = pathlib.Path(os.environ['M69_ROOT'])
args = sys.argv[1:]
action = args[2] if args[0] in ('-S', '-L') else args[0]
with (root / 'trace').open('a') as log:
    log.write(action + '\n')
if action == 'display-message':
    print('0' if args[-1] == '#{pane_in_mode}' else '0|1|2|' + str(root / 'tmux.sock') + '|')
elif action == 'capture-pane':
    print((root / 'screen').read_text())
elif action == 'load-buffer':
    sys.stdin.buffer.read()
elif action == 'send-keys':
    sys.exit(1)
"#;

fn cli(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    command.args(args).current_dir(root);
    hermetic(&mut command, root);
    command
}

fn hermetic(command: &mut Command, home: &Path) {
    command.env_clear().env("HOME", home);
    for key in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

fn text(output: &Output) -> String {
    format!(
        "exit={:?}\n{}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[track_caller]
fn assert_named_send_refused(screen: &str) {
    let workspace = TempWorkspace::new("m69", "named");
    let root = workspace.path();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(root.join(".team/runtime")).unwrap();
    fs::write(root.join("screen"), screen).unwrap();
    let tmux = root.join("bin/tmux");
    fs::write(&tmux, RECORDING_TMUX).unwrap();
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
    let state = json!({"team_key": "alpha", "agents": {"worker": {
        "provider": "claude", "status": "running", "pane_id": "%7", "native_endpoint": "m69"}}});
    fs::write(root.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        std::env::var("PATH").unwrap()
    );

    let output = cli(
        root,
        &[
            "send", "--detail", "worker", "hello", "--team", "alpha", "--json",
        ],
    )
    .env("PATH", path)
    .env("M69_ROOT", root)
    .output()
    .unwrap();
    let shown = text(&output);
    assert_eq!(output.status.code(), Some(1), "{shown}");
    let receipt: Value = serde_json::from_slice(&output.stdout).expect(&shown);
    assert_eq!(receipt["status"], "stored", "{shown}");
    let error = receipt["delivery_error"].as_str().unwrap_or_default();
    assert!(
        error.contains("non_composer: StartupRiskWarning"),
        "{shown}\n{screen}"
    );
    let trace = fs::read_to_string(root.join("trace")).unwrap();
    assert!(trace.contains("capture-pane"), "{trace}");
    assert!(
        !trace.contains("paste-buffer") && !trace.contains("send-keys"),
        "{trace}"
    );
}

#[test]
fn m69_named_send_refuses_the_new_trust_screen() {
    for selected in [YES, NO] {
        assert_named_send_refused(&current(selected));
    }
}

#[test]
fn m69_named_send_still_refuses_the_old_trust_screen() {
    for selected in [YES, NO] {
        assert_named_send_refused(&numbered_old(selected));
    }
}

/// Draws the screen once and records each Enter with whatever was typed before it.
const RECEIVER: &str = r#"import os, signal, sys, tty
from pathlib import Path
signal.alarm(60)
root = Path(sys.argv[1])
tty.setraw(0)
os.write(1, (root / "screen").read_text().replace("\n", "\r\n").encode())
with (root / "keys").open("ab", buffering=0) as keys:
    (root / "drawn").touch()
    while True:
        data = os.read(0, 65536)
        if not data:
            break
        keys.write(data)
"#;

struct Server {
    socket: String,
    tmux_root: proc_guard::TmuxRoot,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
            .output();
        self.tmux_root.close();
    }
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture never wrote {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Raw send to a real pane. Returns the CLI result and every byte the pane received.
fn raw_send(screen: &str, dialect: Option<&str>) -> (Output, String) {
    let workspace = TempWorkspace::new("m69", "raw");
    let root = workspace.path();
    fs::write(root.join("screen"), screen).unwrap();
    fs::write(root.join("receiver.py"), RECEIVER).unwrap();
    let tmux_root = proc_guard::TmuxRoot::new();
    let socket = tmux_root
        .path()
        .join("m69.sock")
        .to_str()
        .unwrap()
        .to_string();
    let server = Server { socket, tmux_root };
    let mut start = Command::new("tmux");
    hermetic(&mut start, root);
    server.tmux_root.configure(&mut start);
    let receiver = format!("exec python3 -I '{0}/receiver.py' '{0}'", root.display());
    let started = start
        .args([
            "-u",
            "-S",
            &server.socket,
            "-f",
            "/dev/null",
            "new-session",
            "-d",
        ])
        .args(["-x", "120", "-y", "40", "-P", "-F", "#{pane_id}", &receiver])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", text(&started));
    let pane = String::from_utf8(started.stdout).unwrap();
    wait_for(&root.join("drawn"));
    // The receiver has written the screen; let tmux finish drawing it.
    std::thread::sleep(Duration::from_millis(200));

    let mut args = vec!["send", "--socket", &server.socket, "--pane", pane.trim()];
    args.extend(dialect.iter().flat_map(|name| ["--dialect", name]));
    args.extend(["hello", "--json"]);
    let mut command = cli(root, &args);
    server.tmux_root.configure(&mut command);
    let output = command.output().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let keys = fs::read(root.join("keys")).unwrap();
    (output, String::from_utf8_lossy(&keys).into_owned())
}

#[track_caller]
fn assert_raw_send_refused(screen: &str) {
    for dialect in [None, Some("enter"), Some("codex"), Some("claude")] {
        let (output, keys) = raw_send(screen, dialect);
        let shown = text(&output);
        assert_eq!(
            keys, "",
            "{dialect:?} typed into a trust screen: {shown}\n{screen}"
        );
        assert_eq!(output.status.code(), Some(1), "{dialect:?}: {shown}");
        assert!(
            shown.contains("non_composer: StartupRiskWarning"),
            "{dialect:?}: {shown}"
        );
    }
}

#[test]
fn m69_raw_send_refuses_the_new_trust_screen_with_yes_selected() {
    assert_raw_send_refused(&current(YES));
}

#[test]
fn m69_raw_send_refuses_the_new_trust_screen_with_no_selected() {
    assert_raw_send_refused(&current(NO));
}

#[test]
fn m69_raw_send_still_refuses_the_old_trust_screen() {
    assert_raw_send_refused(&numbered_old(YES));
}

/// The refusal is about trust dialogs, not about any pane that mentions one.
#[test]
fn m69_raw_send_still_reaches_a_pane_that_only_mentions_trust() {
    let (output, keys) = raw_send(
        "Do you trust this folder?\nTrust this folder?\n",
        Some("enter"),
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert!(keys.contains("hello") && keys.ends_with('\r'), "{keys:?}");
}
