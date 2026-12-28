// r6-hermetic-static-guard: real-machine isolation. The lab sets a private HOME and a private TMUX socket below one
// owned root, which is also the workspace; dropping it closes that tmux server and removes the root. Every command
// starts there with all TMUX* and TEAM_AGENT_* variables removed, TEAM_AGENT_WORKSPACE among them.
//! M73: stopping a Codex teammate that is asking for permission to run a command. The stop presses Escape once to
//! decline the command, waits for the empty composer, and only then types /exit. It never approves the command.
//!
//! The seat is the contract seat lab in support/contract_tui.rs. Its pane first plays the screens a test scripts and
//! records every byte it receives there, with the number of key intents then in the seat's journal. After the last
//! screen the lab's own Codex composer takes over. No real Codex runs.
//!
//! r_* cases are RED on 3abf898a; g_* cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{wait_for, Composer, History, Lab, OWN, READY, SEAT, TEAM};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use team_agent::contract_runtime::{backend::root_for, config::RoleConfig, prompt::Prompt};
use team_agent_contract::contract::{delivery::*, hooks::*, probe::*, types::*};
use team_agent_contract::host::clock::RealClock;
use team_agent_contract::host::command::OutputLimits;
use team_agent_contract::host::digest;
use team_agent_contract::host::files::{DirectoryReceipt, ScopedDirectory};
use team_agent_contract::host::process::{sample_process, ProcessState};
use team_agent_contract::host::tmux::HostLimits;
use team_agent_contract::orchestration::{
    lifecycle::LifecycleHost, physical::*, store::SeatStatus, Error,
};
use team_agent_contract::providers::codex::{
    interaction::*, CodexAdapter, McpStdio, CODEX_DESCRIPTOR,
};

const PREDICATE: &str = "codex-command-approval";
const TITLE: &str = "Would you like to run the following command?";
const DECLINE: &str = "No, and tell Codex what to do differently (esc)";
const FOOTER: &str = "Press enter to confirm or esc to cancel";
const NOT_READY: &str = "graceful exit composer not ready";
const ESCAPE_SENT: &str = "; Escape sent to decline a command approval";
/// Long enough for a stop that should work, and for one that should give up.
const ENOUGH: Duration = Duration::from_secs(15);
const SHORT: Duration = Duration::from_secs(4);

// ---- screens --------------------------------------------------------------------------------

fn approval(command: &str) -> String {
    format!(
        "  >_ OpenAI Codex (v0.177.3)\n\n› please run it\n\n  {TITLE}\n\n  $ {command}\n\n› 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with this (p)\n  3. {DECLINE}\n\n  {FOOTER}"
    )
}

fn composer(above: &str, input: &str) -> String {
    let rule = "─".repeat(120);
    format!("{above}\n\n{rule}\n› {input}\n{rule}\n  {OWN}\n  ← for agents · ? for shortcuts")
}

fn file_edit() -> String {
    approval("x").replace(TITLE, "Would you like to make the following edits?")
}

/// The rows a narrow pane breaks in two.
fn wrapped(row: &str) -> String {
    let (head, tail) = row.split_at(row.rfind(' ').unwrap());
    approval("touch ran").replace(row, &format!("{head}\n    {}", tail.trim()))
}

const UPDATE: &str = "  Update available · 0.177.3 → 0.178.0\n\n› 1. Update now\n  2. Skip\n  3. Skip until next version\n\n  enter continue · esc skip";
const TRUST: &str = "  Folder access\n\n  Trust this folder? Codex can read, edit, and run files here.\n\n› 1. Trust and continue\n  2. Quit\n\n  enter continue · esc quit";
const UNKNOWN: &str = "  Pick a colour\n\n› 1. Red\n  2. Blue\n\n  enter choose · esc back";

/// Screens that are not the command approval, with the surface each one has.
fn other_screens() -> Vec<(&'static str, String, InputSurface)> {
    use InputSurface::*;
    vec![
        (
            "no footer",
            approval("touch ran").replace(FOOTER, ""),
            ShellOrUnknown,
        ),
        (
            "text after the footer",
            approval("touch ran") + "\n\n  one more row",
            ShellOrUnknown,
        ),
        (
            "no decline option",
            approval("touch ran").replace(DECLINE, "No"),
            ShellOrUnknown,
        ),
        (
            "no title",
            approval("touch ran").replace(TITLE, "Continue?"),
            ShellOrUnknown,
        ),
        ("wrapped footer", wrapped(FOOTER), ShellOrUnknown),
        ("wrapped decline option", wrapped(DECLINE), ShellOrUnknown),
        ("wrapped title", wrapped(TITLE), ShellOrUnknown),
        ("file edit approval", file_edit(), ShellOrUnknown),
        ("unknown list", UNKNOWN.into(), ShellOrUnknown),
        ("plain shell", "$ ls\nfile".into(), ShellOrUnknown),
        ("update screen", UPDATE.into(), StartupRiskWarning),
        ("folder trust screen", TRUST.into(), StartupRiskWarning),
        (
            "busy",
            composer(
                "• Working (3s • esc to interrupt)",
                "Ask Codex to do anything",
            ),
            Busy,
        ),
        (
            "draft",
            composer("", "half a thought"),
            ComposerContainsPaste,
        ),
        // The words of an answered approval stay in the history above a live composer.
        (
            "approval in the history",
            composer(&approval("touch ran"), "half a thought"),
            ComposerContainsPaste,
        ),
    ]
}

// ---- what the screen is ---------------------------------------------------------------------

fn adapter() -> CodexAdapter {
    CodexAdapter::new(McpStdio {
        executable: "/fake/candidate".into(),
        arguments: vec![],
        environment: Default::default(),
    })
    .unwrap()
}

fn observe(text: &str, operation: Operation, profile: &str) -> InteractionObservation {
    let scope = EvidenceScope {
        identity: InstanceIdentity {
            scope: ScopeId::new("scope").unwrap(),
            seat: SeatId::new(SEAT).unwrap(),
            instance: InstanceId::new("instance").unwrap(),
            generation: Generation(1),
        },
        endpoint: "/owned/tmux.sock".into(),
        pane: "%0".into(),
        binding: "owned".into(),
        session: None,
        sequence: 1,
        observed_at: Duration::ZERO,
        valid_for: Duration::from_secs(2),
        source: "fixture".into(),
    };
    adapter().interpret(&CaptureFrame {
        scope,
        text: text.into(),
        cwd: None,
        input: None,
        baseline: None,
        profile_id: profile.into(),
        operation,
        message: None,
        attempt: None,
        after_step: None,
        paste_latch: PasteLatch::NeverSeen,
    })
}

#[test]
fn r_a_command_approval_is_named_and_its_surface_stays_unknown() {
    let screen = approval("touch ran");
    let moved = |to: &str| {
        screen
            .replace("› 1.", "  1.")
            .replace(&format!("  {to}."), &format!("› {to}."))
    };
    for (label, text) in [
        ("first option selected", screen.clone()),
        ("second option selected", moved("2")),
        ("decline selected", moved("3")),
        (
            "decline is option 2",
            screen
                .replace(
                    "  2. Yes, and don't ask again for commands that start with this (p)\n",
                    "",
                )
                .replace("  3.", "  2."),
        ),
        ("ultra effort prompt", screen.replace("› 1.", "» 1.")),
        ("blank rows below", screen.clone() + "\n\n\n"),
        (
            "command of several rows",
            approval("printf 'a\n    b'\n    touch ran"),
        ),
    ] {
        for operation in [Operation::Stop, Operation::OrdinarySend] {
            let seen = observe(&text, operation, PROFILE);
            assert_eq!(seen.surface, InputSurface::ShellOrUnknown, "{label}");
            assert_eq!(
                seen.predicate.as_deref(),
                Some(PREDICATE),
                "{label}, {operation:?}:\n{text}"
            );
        }
    }
}

#[test]
fn g_other_screens_are_not_named_a_command_approval() {
    for (label, text, surface) in other_screens() {
        let seen = observe(&text, Operation::Stop, PROFILE);
        assert_eq!(seen.surface, surface, "{label}:\n{text}");
        assert_ne!(
            seen.predicate.as_deref(),
            Some(PREDICATE),
            "{label}:\n{text}"
        );
    }
    let seen = observe(&approval("touch ran"), Operation::Stop, "another-profile");
    assert_eq!(
        (seen.surface, seen.predicate),
        (InputSurface::ShellOrUnknown, None),
        "another profile"
    );
}

// ---- the pane process -----------------------------------------------------------------------

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(split) = args.iter().position(|arg| arg == "--") {
        if args.get(split + 2).is_some_and(|mode| mode == "own") {
            play(Path::new(&args[split + 1]));
        }
    }
    contract_tui::fake_codex_tui_main();
}

fn stty(args: &[&str]) {
    assert!(Command::new("stty").args(args).status().unwrap().success());
}

fn draw(text: &str) {
    let mut out = std::io::stdout().lock();
    write!(
        out,
        "\x1b[?2004h\x1b[2J\x1b[H{}",
        text.replace('\n', "\r\n")
    )
    .unwrap();
    out.flush().unwrap();
}

/// Show an empty composer, then the scripted screens; return after the last one is answered.
fn play(state: &Path) {
    stty(&["raw", "-echo", "min", "0", "time", "1"]);
    draw(&composer("", &READY["› ".len()..]));
    let (script, loaded) = (state.join("screens"), state.join("screens.loaded"));
    let mut screens: VecDeque<Value> = VecDeque::new();
    loop {
        if std::fs::rename(&script, &loaded).is_ok() {
            screens = serde_json::from_slice(&std::fs::read(&loaded).unwrap()).unwrap();
            draw(screens[0]["text"].as_str().unwrap());
        }
        let bytes = receive(state, screens.front());
        let Some(screen) = screens.front() else {
            continue;
        };
        if !bytes.contains(&27) || screen["escape"] == "ignored" {
            continue;
        }
        if screen["escape"] == "slow" {
            // Codex has the key but still shows the dialog. Anything typed now lands on it.
            std::thread::sleep(Duration::from_millis(1500));
            receive(state, screens.front());
        }
        screens.pop_front();
        match screens.front() {
            Some(next) => draw(next["text"].as_str().unwrap()),
            None => break,
        }
    }
    stty(&["min", "1", "time", "0"]);
}

fn receive(state: &Path, screen: Option<&Value>) -> Vec<u8> {
    let mut buffer = [0; 512];
    let read = std::io::stdin().lock().read(&mut buffer).unwrap();
    if read > 0 {
        let intents = intents(&state.parent().unwrap().join("native"));
        let line = json!({"screen": screen.map(|screen| &screen["text"]), "bytes": buffer[..read], "intents": intents});
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state.join("keys"))
            .unwrap();
        writeln!(log, "{line}").unwrap();
    }
    buffer[..read].to_vec()
}

/// The key intents in the seat's own attempt journals.
fn intents(directory: &Path) -> usize {
    let journals = std::fs::read_dir(directory).unwrap().flatten();
    journals
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("attempt-"))
        .map(|entry| {
            std::fs::read_to_string(entry.path())
                .unwrap()
                .matches(r#""kind":"ActionIntent""#)
                .count()
        })
        .sum()
}

// ---- the seat -------------------------------------------------------------------------------

/// A scripted screen and what Escape does there: answered, slow or ignored.
type Screen<'a> = (&'a str, &'a str);

fn put(state: &Path, screens: &[Screen]) {
    let script: Vec<Value> = screens
        .iter()
        .map(|(text, escape)| json!({"text": text, "escape": escape}))
        .collect();
    std::fs::write(state.join("screens.new"), json!(script).to_string()).unwrap();
    std::fs::rename(state.join("screens.new"), state.join("screens")).unwrap();
}

fn capture(tmux: &Path, socket: &Path, pane: &str) -> String {
    let out = Command::new(tmux)
        .arg("-S")
        .arg(socket)
        .args(["capture-pane", "-p", "-t", pane])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Script the screens and wait until the first one is on the pane.
fn show(lab: &Lab, screens: &[Screen]) {
    put(&lab.state, screens);
    wait_for("the scripted screen", || {
        lab.state.join("screens.loaded").exists()
            && !lab.state.join("screens").exists()
            && lab.server.capture(&lab.pane).trim_end() == screens[0].0.trim_end()
    });
}

fn lab(label: &str, screens: &[Screen]) -> Lab {
    let lab = Lab::new(label, Composer::Ready, History::None);
    show(&lab, screens);
    lab
}

/// A person's Escape ends the script, so the lab's own empty composer is on the pane.
fn idle_lab(label: &str) -> Lab {
    let lab = lab(label, &[("  one moment", "answered")]);
    lab.server.ok(&["send-keys", "-t", &lab.pane, "Escape"]);
    wait_for("the lab's composer", || {
        lab.server.capture(&lab.pane).contains(READY)
    });
    lab
}

/// What each scripted screen received: the screen, the bytes, and the intents journaled by then.
fn keys(lab: &Lab) -> Vec<(String, String, u64)> {
    let log = std::fs::read_to_string(lab.state.join("keys")).unwrap_or_default();
    log.lines()
        .map(|line| {
            let line: Value = serde_json::from_str(line).unwrap();
            let bytes: Vec<u8> = serde_json::from_value(line["bytes"].clone()).unwrap();
            let screen = line["screen"]
                .as_str()
                .unwrap_or("before any screen")
                .to_owned();
            (
                screen,
                String::from_utf8_lossy(&bytes).into_owned(),
                line["intents"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// Exactly these screens got a key; it was one Escape each, journaled before it arrived.
#[track_caller]
fn assert_escapes(lab: &Lab, screens: &[&str]) {
    let keys = keys(lab);
    let got: Vec<(&str, &str)> = keys
        .iter()
        .map(|(screen, bytes, _)| (screen.as_str(), bytes.as_str()))
        .collect();
    let want: Vec<(&str, &str)> = screens.iter().map(|screen| (*screen, "\x1b")).collect();
    assert_eq!(
        got, want,
        "one Escape on each command approval and nothing else"
    );
    for (index, (_, _, intents)) in keys.iter().enumerate() {
        assert!(
            *intents > index as u64,
            "Escape {} arrived before its intent was journaled ({intents})",
            index + 1
        );
    }
}

fn alive(lab: &Lab) -> bool {
    sample_process(&lab.process) == ProcessState::Alive
}

/// The composer got the exit command once and nothing else, and the process is gone.
#[track_caller]
fn assert_exited(lab: &Lab) {
    assert_eq!(lab.inputs(), "/exit\r", "typed into the composer");
    assert_eq!(sample_process(&lab.process), ProcessState::Exited);
}

#[derive(Debug, PartialEq)]
struct Refused {
    no_effect: bool,
    reason: String,
}

/// The public stop of the runtime, on the lab's recorded seat, with the provider's own controls.
fn stop_with(
    lab: &Lab,
    name: &str,
    budget: Duration,
    interaction: Option<&dyn InteractionHook>,
) -> Result<(), Refused> {
    let seat = lab.seat().unwrap();
    let candidate = lab.binding.candidate_sha256;
    let adapter = adapter();
    let mut hooks = adapter.hooks();
    if let Some(interaction) = interaction {
        hooks.interaction = HookBinding::Bound(interaction);
    }
    let clock = RealClock::new();
    let registration = Registration {
        descriptor: &CODEX_DESCRIPTOR,
        hooks: &hooks,
        controls: CONTROLS,
        startup: None,
        session_panel: None,
    };
    let settings = PhysicalSettings {
        tmux: lab.binding.tmux.clone(),
        limits: HostLimits {
            command_output: OutputLimits {
                stdout: 256 * 1024,
                stderr: 65536,
                stdin: 2 * 1024 * 1024,
            },
            max_script_bytes: 128 * 1024,
            max_capture_bytes: 256 * 1024,
            max_payload_bytes: 1024 * 1024,
            max_executable_bytes: 1024 * 1024 * 1024,
            poll_interval: Duration::from_millis(100),
            columns: 120,
            rows: 40,
        },
        action_budget: budget,
        freshness: Duration::from_secs(2),
        journal_bytes: 2 * 1024 * 1024,
    };
    let mut runtime = PhysicalRuntime::new(
        registration,
        settings,
        OperationId::new(name).unwrap(),
        &clock,
    )
    .unwrap();
    runtime.evidence = PROFILES[0]
        .operations
        .iter()
        .map(|operation| CapabilityEvidence {
            provider: seat.provider.clone(),
            native: seat.native.clone(),
            profile_id: PROFILE.into(),
            policy_sha256: POLICY,
            candidate_sha256: candidate,
            evidence_sha256: candidate,
            kind: EvidenceKind::Native,
            operation: *operation,
            channel: Channel::Tmux,
        })
        .collect();
    runtime.stop(&seat).map_err(|error| match error {
        Error::StopNoEffect(reason) => Refused {
            no_effect: true,
            reason,
        },
        other => Refused {
            no_effect: false,
            reason: format!("{other:?}"),
        },
    })
}

fn stop(lab: &Lab, name: &str, budget: Duration) -> Result<(), Refused> {
    stop_with(lab, name, budget, None)
}

/// A stop that gave up after its Escape: retryable, and it says that a key was sent.
#[track_caller]
fn assert_refused_after_escape(stopped: Result<(), Refused>) {
    let refused = stopped.expect_err("the composer never came back");
    assert!(
        refused.no_effect
            && refused.reason.starts_with("graceful exit ")
            && refused.reason.ends_with(ESCAPE_SENT),
        "{refused:?}"
    );
}

// ---- declining ------------------------------------------------------------------------------

macro_rules! seat_tests {
    ($($(#[$doc:meta])* fn $name:ident() $body:block)*) => {$(
        $(#[$doc])*
        #[test]
        #[cfg_attr(not(target_os = "macos"), ignore = "the Codex input profile is declared for macOS only")]
        fn $name() $body
    )*};
}

seat_tests! {
    fn r_a_stop_declines_the_command_with_one_escape_and_then_exits() {
        let ask = approval("touch ran");
        let lab = lab("once", &[(&ask, "answered")]);
        assert_eq!(stop(&lab, "stop-1", ENOUGH), Ok(()));
        assert_escapes(&lab, &[&ask]);
        assert_exited(&lab);
    }

    /// The dialog stays on the pane after the key: no second Escape, and no /exit into it.
    fn r_a_stop_waits_for_the_composer_after_its_escape() {
        let ask = approval("touch ran");
        let lab = lab("slow", &[(&ask, "slow")]);
        assert_eq!(stop(&lab, "stop-1", ENOUGH), Ok(()));
        assert_escapes(&lab, &[&ask]);
        assert_exited(&lab);
    }

    fn r_a_different_command_approval_gets_its_own_escape() {
        let (first, second) = (approval("touch ran"), approval("rm -rf build"));
        let lab = lab("two", &[(&first, "answered"), (&second, "answered")]);
        assert_eq!(stop(&lab, "stop-1", ENOUGH), Ok(()));
        assert_escapes(&lab, &[&first, &second]);
        assert_exited(&lab);
    }

    fn r_an_identical_screen_gets_no_second_escape_and_the_stop_can_be_repeated() {
        let ask = approval("touch ran");
        for (label, screens) in [
            ("ignored", vec![(ask.as_str(), "ignored")]),
            ("repeated", vec![(ask.as_str(), "answered"), (ask.as_str(), "answered")]),
        ] {
            let lab = lab(label, &screens);
            assert_refused_after_escape(stop(&lab, "stop-1", SHORT));
            assert_escapes(&lab, &[&ask]);
            assert!(alive(&lab) && lab.inputs().is_empty(), "{label}: the seat still runs");
            show(&lab, &[(&ask, "answered")]);
            assert_eq!(stop(&lab, "stop-2", ENOUGH), Ok(()), "{label}: a new stop");
            assert_escapes(&lab, &[&ask, &ask]);
            assert_exited(&lab);
        }
    }

    /// Declining may leave something else on the pane. The usual rules hold for it.
    fn r_what_shows_after_the_escape_gets_no_key() {
        let ask = approval("touch ran");
        let draft = composer("", "half a thought");
        for (label, next) in [("draft", draft.as_str()), ("unknown", UNKNOWN), ("edits", &file_edit())] {
            let lab = lab(label, &[(&ask, "answered"), (next, "ignored")]);
            assert_refused_after_escape(stop(&lab, "stop-1", SHORT));
            assert_escapes(&lab, &[&ask]);
            assert_eq!(lab.server.capture(&lab.pane).trim_end(), next, "{label}: left as it was");
            assert!(alive(&lab), "{label}");
        }
    }

    fn r_no_escape_is_sent_while_the_seats_input_is_in_use() {
        let ask = approval("touch ran");
        let lab = lab("lane", &[(&ask, "answered")]);
        let directory = lab.seat().unwrap().physical.unwrap().directory;
        let lane = ScopedDirectory::reopen(directory).unwrap().try_lane().unwrap();
        std::thread::scope(|scope| {
            let stopping = scope.spawn(|| stop(&lab, "stop-1", ENOUGH));
            std::thread::sleep(Duration::from_secs(2));
            let early = keys(&lab);
            drop(lane);
            assert_eq!(early, [], "while another writer held the input");
            assert_eq!(stopping.join().unwrap(), Ok(()), "once the input was free");
        });
        assert_escapes(&lab, &[&ask]);
        assert_exited(&lab);
    }

    /// The approval may be answered by someone else between the stop's look at it and its key.
    fn r_the_screen_is_read_again_with_the_input_held_before_the_escape() {
        let ask = approval("touch ran");
        for (label, swap) in [("again", false), ("swapped", true)] {
            let lab = lab(label, &[(&ask, "answered")]);
            let watch = Watch {
                codex: adapter(),
                directory: lab.seat().unwrap().physical.unwrap().directory,
                state: lab.state.clone(),
                tmux: (lab.binding.tmux.clone(), lab.server.socket.clone(), lab.pane.clone()),
                swap: AtomicBool::new(swap),
                swapped: AtomicBool::new(false),
                held: AtomicBool::new(false),
            };
            let stopped = stop_with(&lab, "stop-1", if swap { SHORT } else { ENOUGH }, Some(&watch));
            if watch.swapped.load(Ordering::SeqCst) {
                assert_escapes(&lab, &[]);
                let refused = stopped.expect_err("an unknown screen stays");
                assert!(refused.no_effect && !refused.reason.contains("Escape"), "no key was sent: {refused:?}");
                assert!(alive(&lab));
            } else {
                assert!(watch.held.load(Ordering::SeqCst), "{label}: never read as an approval with the input held: {stopped:?}");
                assert_eq!(stopped, Ok(()), "{label}");
                assert_escapes(&lab, &[&ask]);
            }
        }
    }
}

/// Codex's own reading. It notes whether an approval was read with the seat's input held. With swap set, the
/// approval gives way to an unknown screen right after it is first read without the input held.
struct Watch {
    codex: CodexAdapter,
    directory: DirectoryReceipt,
    state: PathBuf,
    tmux: (PathBuf, PathBuf, String),
    swap: AtomicBool,
    swapped: AtomicBool,
    held: AtomicBool,
}

impl InteractionHook for Watch {
    fn interpret(&self, frame: &CaptureFrame) -> InteractionObservation {
        let seen = self.codex.interpret(frame);
        if seen.predicate.as_deref() != Some(PREDICATE) {
            return seen;
        }
        if ScopedDirectory::reopen(self.directory.clone())
            .unwrap()
            .try_lane()
            .is_err()
        {
            self.held.store(true, Ordering::SeqCst);
        } else if self.swap.swap(false, Ordering::SeqCst) {
            put(&self.state, &[(UNKNOWN, "ignored")]);
            let (tmux, socket, pane) = &self.tmux;
            wait_for("the unknown screen", || {
                capture(tmux, socket, pane).trim_end() == UNKNOWN
            });
            self.swapped.store(true, Ordering::SeqCst);
        }
        seen
    }
}

// ---- the shipped commands -------------------------------------------------------------------

/// The role snapshot and the runtime spec that a live launch leaves for the commands.
fn compiled(lab: Lab) -> Lab {
    let text = "Worker.".to_string();
    let role = RoleConfig {
        id: SeatId::new(SEAT).unwrap(),
        provider: ProviderId::new("codex_tui").unwrap(),
        source: lab
            .root
            .join(".team")
            .join(TEAM)
            .join("agents")
            .join(format!("{SEAT}.md")),
        role: "Worker".into(),
        model: "first-model".into(),
        effort: None,
        bypass: false,
        cli_args: vec![],
        body: text.clone(),
        prompt: Prompt {
            sha256: digest(text.as_bytes()),
            text,
            sources: vec![],
        },
    };
    let path = root_for(&lab.cwd.path, &lab.binding.scope)
        .join(format!("role-{SEAT}-instance-first.json"));
    std::fs::write(path, serde_json::to_vec(&role).unwrap()).unwrap();
    let spec = team_agent::compiler::compile_team(&lab.root.join(".team").join(TEAM)).unwrap();
    let path = team_agent::model::paths::runtime_spec_path(&lab.cwd.path, TEAM);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, team_agent::model::yaml::dumps(&spec)).unwrap();
    lab
}

fn ta(lab: &Lab, args: &[&str]) -> (Option<i32>, Value, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("TMUX") || name.starts_with("TEAM_AGENT_") {
            command.env_remove(&key);
        }
    }
    let out = command
        .args(args)
        .args([
            "--workspace",
            lab.cwd.path.to_str().unwrap(),
            "--team",
            TEAM,
            "--json",
        ])
        .current_dir(&lab.root)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (
        out.status.code(),
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        text,
    )
}

seat_tests! {
    fn r_the_stop_command_stops_an_asking_seat() {
        let ask = approval("touch ran");
        let lab = compiled(lab("cli", &[(&ask, "answered")]));
        let (code, reply, text) = ta(&lab, &["stop", SEAT]);
        assert!(code == Some(0) && reply["ok"] == true, "{text}");
        assert_escapes(&lab, &[&ask]);
        assert_exited(&lab);
        assert_eq!(lab.seat().unwrap().status, SeatStatus::Stopped, "{text}");
    }

    fn r_a_stop_command_that_gave_up_says_a_key_was_sent_and_can_be_repeated() {
        let ask = approval("touch ran");
        let lab = compiled(lab("cli-again", &[(&ask, "ignored")]));
        let (code, _, text) = ta(&lab, &["stop", SEAT]);
        assert_eq!(code, Some(1), "{text}");
        assert_escapes(&lab, &[&ask]);
        assert!(text.contains(ESCAPE_SENT), "{text}");
        assert!(alive(&lab) && lab.seat().unwrap().status != SeatStatus::Stopped, "{text}");
        show(&lab, &[(&ask, "answered")]);
        let (code, _, text) = ta(&lab, &["stop", SEAT]);
        assert_eq!(code, Some(0), "{text}");
        assert_escapes(&lab, &[&ask, &ask]);
        assert_exited(&lab);
    }

    fn r_a_restart_declines_the_command_before_it_replaces_the_seat() {
        let ask = approval("touch ran");
        let lab = lab("restart", &[(&ask, "answered")]);
        let reply = lab.restart();
        assert_eq!(reply["ok"], true, "{}", lab.evidence(&reply));
        assert_escapes(&lab, &[&ask]);
        assert_exited(&lab);
        let seat = lab.seat().unwrap();
        assert_eq!(seat.identity.generation, Generation(2), "{reply}");
        assert_eq!(sample_process(&seat.physical.unwrap().process), ProcessState::Alive, "{reply}");
    }

    // ---- guards -----------------------------------------------------------------------------

    fn g_a_stop_sends_no_key_to_any_other_screen() {
        let screens = other_screens();
        let lab = lab("others", &[(&screens[0].1, "ignored")]);
        for (index, (label, text, _)) in screens.iter().enumerate() {
            show(&lab, &[(text, "ignored")]);
            let refused = stop(&lab, &format!("stop-{index}"), Duration::from_secs(2)).expect_err(label);
            assert!(refused.no_effect && !refused.reason.contains("Escape"), "{label}: {refused:?}");
            assert_escapes(&lab, &[]);
            assert!(alive(&lab) && lab.inputs().is_empty(), "{label}");
        }
        // A wait that ends between two looks at the pane keeps its reason word for word.
        let refused = (0..5).map(|n| stop(&lab, &format!("again-{n}"), SHORT).unwrap_err()).find(|r| r.reason == NOT_READY);
        assert!(refused.is_some(), "no stop gave the reason {NOT_READY:?}");
    }

    fn g_an_idle_seat_is_stopped_and_restarted_as_before() {
        let stopped = idle_lab("idle");
        assert_eq!(stop(&stopped, "stop-1", ENOUGH), Ok(()));
        assert_exited(&stopped);
        drop(stopped);
        let by_command = compiled(idle_lab("idle-cli"));
        let (code, reply, text) = ta(&by_command, &["stop", SEAT]);
        assert!(code == Some(0) && reply["ok"] == true, "{text}");
        assert_exited(&by_command);
        assert_eq!(by_command.seat().unwrap().status, SeatStatus::Stopped, "{text}");
        drop(by_command);
        let restarted = idle_lab("idle-restart");
        let reply = restarted.restart();
        assert_eq!(reply["ok"], true, "{}", restarted.evidence(&reply));
        assert_exited(&restarted);
    }

    fn g_a_message_to_an_asking_seat_types_nothing() {
        let ask = approval("touch ran");
        let lab = lab("send", &[(&ask, "ignored")]);
        let reply = lab.send("please also check the tests", false);
        assert_escapes(&lab, &[]);
        assert!(alive(&lab) && lab.inputs().is_empty(), "{reply}");
        assert_eq!(lab.server.capture(&lab.pane).trim_end(), ask, "{reply}");
    }

    /// The submit policy is unchanged, so seats started before the fix can still be stopped.
    fn g_the_input_policy_is_the_recorded_one() {
        assert_eq!(POLICY, digest(POLICY_RECIPE.as_bytes()));
        assert_eq!(CONTROLS.iter().map(|control| control.command).collect::<Vec<_>>(), ["/exit"]);
        assert!(matches!(&PROFILES[0].policy, Support::Supported(policy) if policy.max_submit_keys == 1));
    }
}
