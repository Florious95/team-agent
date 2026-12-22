//! Claude provider startup trust-prompt parity contracts.
//!
//! Claude Code has a workspace-trust startup menu distinct from Codex. The public provider
//! startup-prompt seam must recognize and handle it before launch/restart/tick readiness and before
//! delivery injects task text into the pane.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[path = "support/mcp_sim_harness.rs"]
#[allow(dead_code)]
mod mcp_sim_harness;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::collections::BTreeMap;
use std::path::Path;
#[path = "support/temp_workspace.rs"]
mod temp_workspace;
use std::sync::Mutex;

use serde_json::{json, Value};
use team_agent::model::enums::{PaneLiveness, Provider};
use team_agent::provider::get_adapter;
use team_agent::transport::{ BackendKind, CaptureRange, CapturedText, Key, PaneField, PaneId, PaneInfo, SessionName, SpawnResult, Target, Transport, TransportError, WindowName };

const CLAUDE_TRUST_YES_ACTIVE: &str = r#"Claude Code

Quick safety check: Is this a project you created or one you trust?
❯ 1. Yes, I trust this folder
  2. No, exit
(Enter to confirm)
"#;

const CLAUDE_TRUST_NO_ACTIVE: &str = r#"Claude Code

Quick safety check: Is this a project you created or one you trust?
  1. Yes, I trust this folder
❯ 2. No, exit
Enter to confirm · Esc to cancel
"#;

const CLAUDE_READY_IDLE: &str = r#"Claude Code
Context left until auto-compact: 91%

❯ /compact
"#;

#[test]
fn claude_trust_recognizer_public_shape_exists_and_is_provider_specific() {
    let startup = source("src/provider/startup_prompt.rs");

    assert!(
        startup.contains("classify_claude_startup_screen"),
        "Claude trust must have a pure recognizer entrypoint; implementation should not hide it inside Codex-specific logic"
    );
    // 1db4e8fa (D2): the recognizer no longer requires the "Quick safety check" title or the
    // "Enter to confirm" footer, so it no longer needs them as source markers. Those two markers
    // are checked against the real Claude capture below instead.
    for needle in [
        "Is this a project you created or one you trust?",
        "Yes, I trust this folder",
        "No, exit",
        "claude_workspace_trust",
    ] {
        assert!(
            startup.contains(needle),
            "Claude pure recognizer/handler must include real Claude trust shape marker {needle:?}"
        );
    }
    assert!(
        startup.contains("StartupScreenDecision::AnswerWorkspaceTrust"),
        "active Claude trust with selector on Yes must classify to AnswerWorkspaceTrust"
    );
    for marker in ["Quick safety check", "Enter to confirm"] {
        assert!(
            CLAUDE_TRUST_YES_ACTIVE.contains(marker),
            "fixture must stay the real Claude capture carrying {marker:?}"
        );
    }
    assert_eq!(
        team_agent::provider::classify_claude_startup_screen(CLAUDE_TRUST_YES_ACTIVE),
        team_agent::provider::StartupScreenDecision::AnswerWorkspaceTrust,
        "the real Claude `Quick safety check` capture with the selector on Yes must classify to AnswerWorkspaceTrust"
    );
}

#[test]
fn claude_active_yes_trust_handler_sends_exactly_enter_not_digit_one() {
    let transport = ScriptedTransport::new([CLAUDE_TRUST_YES_ACTIVE, CLAUDE_READY_IDLE]);
    let target = Target::Pane(PaneId::new("%1"));

    let handled = get_adapter(Provider::Claude).handle_startup_prompts(&transport, &target, 3, 0.0);

    assert_eq!(
        handled
            .iter()
            .map(|item| (item.prompt.as_str(), item.action.as_str()))
            .collect::<Vec<_>>(),
        vec![("claude_workspace_trust", "sent_enter")],
        "Claude active Yes trust prompt must be handled as claude_workspace_trust/sent_enter; handled={handled:?}"
    );
    let sent = transport.sent_keys();
    assert_eq!(
        sent,
        vec![vec![Key::Enter]],
        "Claude trust auto-answer must send exactly Enter, not character '1' or task text; sent={sent:?}"
    );
}

/// D2 (ratified): 1db4e8fa makes the worker-owned startup handler move a `No, exit` selector
/// to Yes before confirming, and a351bb99 extends this to the current unnumbered No-first
/// dialog. The `No, exit` choice itself is still never auto-answered: a bare Enter would
/// confirm it and exit Claude. This seam has no pane-owner context; the leader-pane negative
/// (never auto-answered) lives in `src/leader/start.rs` (D2 ruling X-narrow).
#[test]
fn claude_no_active_trust_prompt_is_not_auto_answered() {
    let target = Target::Pane(PaneId::new("%2"));

    // C1a: the active No selector is moved to Yes with exactly one [Up, Enter].
    let transport = ScriptedTransport::new([CLAUDE_TRUST_NO_ACTIVE, CLAUDE_READY_IDLE]);
    let handled = get_adapter(Provider::Claude).handle_startup_prompts(&transport, &target, 3, 0.0);
    let sent = transport.sent_keys();
    assert!(
        !sent.iter().any(|keys| keys.as_slice() == [Key::Enter]),
        "with the selector on `No, exit`, a bare Enter would confirm `No, exit`; sent={sent:?}"
    );
    // `Key` has no character variant, so a digit `1` could only reach the pane as text.
    assert!(
        transport.injects().is_empty(),
        "Claude trust must not type digit `1` or any text into the pane; injects={:?}",
        transport.injects()
    );
    assert_eq!(
        sent,
        vec![vec![Key::Up, Key::Enter]],
        "worker startup must move the selector from `No, exit` to Yes, then confirm, in one send"
    );
    assert_eq!(
        handled
            .iter()
            .map(|item| (item.prompt.as_str(), item.action.as_str()))
            .collect::<Vec<_>>(),
        vec![("claude_workspace_trust", "selected_trust")],
        "handled={handled:?}"
    );

    // C1b: a No-selected trust dialog above the ready composer is stale (dcdb5886).
    let stale = format!("{CLAUDE_TRUST_NO_ACTIVE}\n{CLAUDE_READY_IDLE}");
    let transport = ScriptedTransport::new([stale.as_str()]);
    let handled = get_adapter(Provider::Claude).handle_startup_prompts(&transport, &target, 3, 0.0);
    assert_eq!(transport.sent_keys(), Vec::<Vec<Key>>::new(), "stale trust dialog must get no keys");
    assert!(handled.is_empty(), "stale trust dialog must not be handled; handled={handled:?}");

    // C1c: a `No, exit` selector without the trust question is not a trust dialog.
    let transport = ScriptedTransport::new([
        "Allow this command?\n  1. Yes, I trust this folder\n❯ 2. No, exit",
    ]);
    let handled = get_adapter(Provider::Claude).handle_startup_prompts(&transport, &target, 3, 0.0);
    assert_eq!(transport.sent_keys(), Vec::<Vec<Key>>::new(), "non-trust menu must get no keys");
    assert!(handled.is_empty(), "non-trust menu must not be handled; handled={handled:?}");
}

#[test]
fn claude_ready_idle_shape_is_not_confused_with_numbered_trust_menu() {
    let startup = source("src/provider/startup_prompt.rs");
    assert!(
        startup.contains("Claude Code") && startup.contains("classify_claude_startup_screen"),
        "Claude ready detection must be provider-specific and must not reuse Codex READY_MARKERS"
    );

    let ready_transport = ScriptedTransport::new([CLAUDE_READY_IDLE]);
    let target = Target::Pane(PaneId::new("%3"));
    let handled =
        get_adapter(Provider::Claude).handle_startup_prompts(&ready_transport, &target, 1, 0.0);
    assert!(
        handled.is_empty() && ready_transport.sent_keys().is_empty(),
        "normal Claude idle prompt should be ready/no-op, not workspace-trust; handled={handled:?} sent={:?}",
        ready_transport.sent_keys()
    );

    let trust_transport = ScriptedTransport::new([CLAUDE_TRUST_YES_ACTIVE]);
    let handled =
        get_adapter(Provider::Claude).handle_startup_prompts(&trust_transport, &target, 1, 0.0);
    assert!(
        handled.iter().any(|item| item.prompt == "claude_workspace_trust"),
        "Claude trust menu contains a numbered selector `❯ 1`, but that must be startup trust, not ready idle; handled={handled:?}"
    );
}


#[test]
fn rejected_copilot_startup_key_is_not_reported_as_handled() {
    let dialog = "Confirm folder trust\nDo you trust the files in this folder?\n❯ 1. Yes\n2. Yes, and remember this folder for future sessions\n3. No (Esc)";
    for rejected in [false, true] {
        let transport = ScriptedTransport { reject_key: rejected, ..ScriptedTransport::new([dialog]) };
        let outcome = get_adapter(Provider::Copilot).handle_startup_prompts_outcome(
            &transport, &Target::Pane(PaneId::new("%1")), 1, 0.0);
        assert_eq!(transport.sent_keys(), vec![vec![Key::Enter]]);
        let actions: Vec<_> = outcome.handled.iter().map(|a| a.action.as_str()).collect();
        if rejected {
            assert!(actions.is_empty() && outcome.capture_error.as_deref().is_some_and(|e| e.contains("fixture key refused")),
                "rejected startup key: handled={actions:?} error={:?}", outcome.capture_error);
        } else {
            assert_eq!(actions, ["sent_enter_yes_session"]);
            assert!(outcome.capture_error.is_none());
        }
    }
}

#[derive(Debug, Default)]
struct ScriptedTransport {
    reject_key: bool,
    screens: std::sync::Arc<Mutex<Vec<String>>>,
    sent: std::sync::Arc<Mutex<Vec<Vec<Key>>>>,
    injects: std::sync::Arc<Mutex<Vec<(Target, String)>>>,
    session_present: bool,
    windows: std::sync::Arc<Mutex<Vec<WindowName>>>,
    targets: std::sync::Arc<Mutex<Vec<PaneInfo>>>,
}

impl Clone for ScriptedTransport {
    fn clone(&self) -> Self {
        Self {
            reject_key: self.reject_key,
            screens: self.screens.clone(),
            sent: self.sent.clone(),
            injects: self.injects.clone(),
            session_present: self.session_present,
            windows: self.windows.clone(),
            targets: self.targets.clone(),
        }
    }
}

impl ScriptedTransport {
    fn new<const N: usize>(screens: [&str; N]) -> Self {
        Self {
            reject_key: false,
            screens: std::sync::Arc::new(Mutex::new(
                screens.into_iter().map(str::to_string).collect(),
            )),
            sent: std::sync::Arc::new(Mutex::new(Vec::new())),
            injects: std::sync::Arc::new(Mutex::new(Vec::new())),
            session_present: true,
            windows: std::sync::Arc::new(Mutex::new(Vec::new())),
            targets: std::sync::Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn sent_keys(&self) -> Vec<Vec<Key>> {
        self.sent.lock().unwrap().clone()
    }

    fn injects(&self) -> Vec<(Target, String)> {
        self.injects.lock().unwrap().clone()
    }

}

impl Transport for ScriptedTransport {
    fn kind(&self) -> BackendKind {
        BackendKind::Tmux
    }

    fn spawn_first(
        &self,
        session: &SessionName,
        window: &WindowName,
        _argv: &[String],
        _cwd: &Path,
        _env: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        Ok(spawn_result(session, window))
    }

    fn spawn_into(
        &self,
        session: &SessionName,
        window: &WindowName,
        _argv: &[String],
        _cwd: &Path,
        _env: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        Ok(spawn_result(session, window))
    }


    fn send_keys(&self, _target: &Target, keys: &[Key]) -> Result<(), TransportError> {
        self.sent.lock().unwrap().push(keys.to_vec());
        if self.reject_key {
            return Err(TransportError::NativeInputNotReady { reason: "fixture key refused".into() });
        }
        Ok(())
    }

    fn capture(
        &self,
        _target: &Target,
        range: CaptureRange,
    ) -> Result<CapturedText, TransportError> {
        let mut screens = self.screens.lock().unwrap();
        let text = if screens.is_empty() {
            String::new()
        } else {
            screens.remove(0)
        };
        Ok(CapturedText { text, range })
    }

    fn query(&self, _target: &Target, _field: PaneField) -> Result<Option<String>, TransportError> {
        Ok(None)
    }

    fn liveness(&self, _pane: &PaneId) -> Result<PaneLiveness, TransportError> {
        Ok(PaneLiveness::Live)
    }

    fn list_targets(&self) -> Result<Vec<PaneInfo>, TransportError> {
        Ok(self.targets.lock().unwrap().clone())
    }

    fn has_session(&self, _session: &SessionName) -> Result<bool, TransportError> {
        Ok(self.session_present)
    }

    fn list_windows(&self, _session: &SessionName) -> Result<Vec<WindowName>, TransportError> {
        Ok(self.windows.lock().unwrap().clone())
    }


    fn kill_session(&self, _session: &SessionName) -> Result<(), TransportError> {
        Ok(())
    }

    fn kill_window(&self, _target: &Target) -> Result<(), TransportError> {
        Ok(())
    }

}

fn spawn_result(session: &SessionName, window: &WindowName) -> SpawnResult {
    SpawnResult {
        pane_id: PaneId::new("%1"),
        session: session.clone(),
        window: window.clone(),
        child_pid: None,
    }
}



fn source(path: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}


/// The trust dialog layout the station surface guard recognizes today.
const CLAUDE_TRUST_ACCESSING_WORKSPACE: &str = "Accessing workspace:\nQuick safety check: Is this a project you created or one you trust?\nYes, I trust this folder\n❯ No, exit\nEnter to confirm · Esc to cancel";

/// M4 re-expression of the retired pump test (`delivery_defers_claude_trust_prompt_…`):
/// a logical send to a Claude seat whose pane shows the trust menu keeps the message
/// durable in the C3 inbox, reports `non_composer`, and never pastes or presses Enter.
#[test]
fn station_send_withholds_input_from_claude_trust_prompt_and_keeps_the_message_durable() {
    assert_station_send_surface(CLAUDE_TRUST_ACCESSING_WORKSPACE, false);
}

/// Same oracle on the numbered menu that the Claude adapter's own trust recognizer
/// accepts (`claude_trust_recognizer_public_shape_exists_and_is_provider_specific`).
#[test]
fn station_send_withholds_input_from_the_numbered_claude_trust_menu() {
    assert_station_send_surface(CLAUDE_TRUST_YES_ACTIVE, false);
    assert_station_send_surface(CLAUDE_TRUST_NO_ACTIVE, false);
}

#[test]
fn normal_claude_composer_is_not_a_trust_dialog() {
    let rule = "─".repeat(40);
    assert_station_send_surface(&format!("Claude Code\n\n{rule}\n❯ \n{rule}"), true);
}

/// M42: a prompt glyph without the composer's two rules may be a dialog's choice row or a
/// half-drawn boot screen, so it gets no input and the message stays in the inbox.
#[test]
fn claude_prompt_glyph_without_a_composer_is_refused() {
    assert_station_send_surface("Claude Code\n\n❯ ", false);
}

fn assert_station_send_surface(screen: &str, ready: bool) {
    use std::os::unix::fs::PermissionsExt;
    let workspace = temp_workspace::TempWorkspace::new("claude-trust", "surface");
    let root = workspace.path();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
    // Synthetic tmux: every capture shows the trust menu; every call is traced.
    let tmux = root.join("bin/tmux");
    std::fs::write(
        &tmux,
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys
root = pathlib.Path(os.environ['TRUST_FIXTURE_ROOT'])
args = sys.argv[1:]
action = args[2] if args[0] in ('-S', '-L') else args[0]
with (root / 'trace.jsonl').open('a') as log:
    log.write(json.dumps(action) + '\n')
if action == 'display-message':
    print('0' if args[-1] == '#{pane_in_mode}' else '0|1|2|' + str(root / 'tmux.sock') + '|')
elif action == 'capture-pane':
    print(os.environ['TRUST_FIXTURE_SCREEN'])
elif action == 'load-buffer':
    sys.stdin.buffer.read()
elif action == 'send-keys':
    sys.exit(1)  # Observer only: never acknowledge a submit to a trust screen.
"#,
    )
    .unwrap();
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.join(".team/runtime/state.json"),
        serde_json::to_vec(&json!({"team_key":"alpha", "agents":{"clauder":{
            "provider":"claude","status":"running","pane_id":"%7","native_endpoint":"synthetic-trust"}}}))
        .unwrap(),
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(root.join("bin"))
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let content = "do not paste this task into the trust menu";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args([
            "send", "--detail", "clauder", content, "--team", "alpha", "--json",
        ])
        .current_dir(root)
        .env("PATH", path)
        .env_remove("TEAM_AGENT_ID")
        .env_remove("TEAM_AGENT_OWNER_TEAM_ID")
        .env_remove("TEAM_AGENT_AGENT_ID")
        .env_remove("TEAM_AGENT_TEAM_ID")
        .env_remove("TEAM_AGENT_WORKSPACE")
        .env("HOME", root)
        .env("TRUST_FIXTURE_ROOT", root)
        .env("TRUST_FIXTURE_SCREEN", screen)
        .output()
        .unwrap();
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("send must answer with a JSON receipt: {diagnostic}"));
    assert_eq!(receipt["status"], "stored", "{diagnostic}");
    // Only the observer sees input; it always refuses the final submit key.
    let inbox = team_agent::inbox_store::read(root, "clauder", 10, Some("alpha")).unwrap();
    assert_eq!(inbox["messages"][0]["content"], content, "message must stay durable");
    let actions: Vec<String> = std::fs::read_to_string(root.join("trace.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    if ready {
        assert!(actions.iter().any(|a| a == "paste-buffer") && actions.iter().any(|a| a == "send-keys"),
            "ready control never reached the observer: {actions:?}; {diagnostic}");
    } else {
        assert!(!actions.iter().any(|a| a == "load-buffer" || a == "paste-buffer" || a == "send-keys"),
            "a screen without a composer got business input: {actions:?}; {diagnostic}");
        assert_ne!(receipt["delivery"], "physical", "{diagnostic}");
        assert!(receipt["delivery_error"].as_str().unwrap_or_default().contains("non_composer"), "{diagnostic}");
    }
}
