//! Claude Code 2.1.354 folder trust. Real CLI, private tmux panes, isolated HOME.
//! Only the provider is scripted: record the raw keys and redraw after confirmation.
#![cfg(unix)]

#[path = "e2e/framework.rs"]
pub mod framework;
#[path = "support/provider_stub.rs"]
mod provider_stub;

use framework::{run_ta_env, ta_binary, wait_for_or_panic, TestWorkspace};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const CURRENT: &str = "Trust this folder?

<workspace>

Files here can run code without asking. Learn more

  No, exit
❯ Yes, I trust this folder

enter to confirm · esc to cancel";

const OLD: &str = "Quick safety check: Is this a project you created or one you trust?
❯ 1. Yes, I trust this folder
  2. No, exit
Enter to confirm · Esc to cancel";

fn no_selected() -> String {
    CURRENT.replace("  No, exit\n❯ Yes", "❯ No, exit\n  Yes")
}

const STUB: &str = r#"#!/usr/bin/env python3
import os, select, signal, sys, tty
from pathlib import Path

root = Path(__file__).parent
claude = Path(__file__).name == "claude"
if "--version" in sys.argv:
    print("2.1.354 (Claude Code)" if claude else "copilot-test-target 1.0.0")
    sys.exit(0)
if "--list-models" in sys.argv:
    print("gpt-5.5")
    sys.exit(0)
if not os.isatty(0):
    sys.exit(0)
if claude and "--dangerously-skip-permissions" not in sys.argv:
    sys.exit("fixture: expected bypass on this launch")
signal.alarm(90)
tty.setraw(0)

def draw(name):
    os.write(1, b"\033[2J\033[H" + (root / name).read_bytes().replace(b"\n", b"\r\n"))

with (root / "keys").open("xb", buffering=0) as keys:
    draw("prompt")
    # A leader runs interactively rather than returning a start receipt. Observe
    # the full startup window, or a quiet interval after the redraw.
    timeout = 18
    while True:
        if not select.select([0], [], [], timeout)[0]:
            (root / "observed").touch()
            timeout = None
            continue
        data = os.read(0, 4096)
        if not data:
            sys.exit(1)
        keys.write(data)
        if b"\r" in data:
            draw("ready")
            timeout = 1
"#;

fn install(ws: &TestWorkspace, provider: &str, prompt: &str) -> String {
    let bin = ws.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let stub = bin.join(provider);
    fs::write(&stub, STUB).unwrap();
    fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        bin.join("prompt"),
        prompt.replace("<workspace>", ws.path().to_str().unwrap()),
    )
    .unwrap();
    fs::write(bin.join("ready"), provider_stub::CLAUDE_READY).unwrap();
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

#[track_caller]
fn assert_pane(ws: &TestWorkspace, socket: &Path, pane: &str, expected: &[u8], launch: &str) {
    let out = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["capture-pane", "-p", "-t", pane])
        .output()
        .unwrap();
    assert!(out.status.success(), "fixture: {out:?}");
    let visible = String::from_utf8(out.stdout).unwrap();
    let keys = fs::read(ws.path().join("bin/keys"))
        .unwrap_or_else(|e| panic!("fixture: no tty capture ({e}): {launch}\n{visible}"));
    assert_eq!(keys, expected, "{launch}\npane:\n{visible}");
    let final_screen = if expected.is_empty() {
        fs::read_to_string(ws.path().join("bin/prompt")).unwrap()
    } else {
        // tmux strips trailing spaces from the composer row.
        provider_stub::CLAUDE_READY.replace("❯ \n", "❯\n")
    };
    assert!(
        visible.contains(final_screen.trim_end()),
        "{launch}\npane:\n{visible}"
    );
}

#[track_caller]
fn worker(provider: &str, prompt: &str, expected: &[u8]) {
    let ws = TestWorkspace::new("m69").with_owned_caller();
    let path = install(&ws, provider, prompt);
    let model = if provider == "claude" {
        "claude-haiku-5-5"
    } else {
        "gpt-5.5"
    };
    let out = run_ta_env(
        &ws,
        &[
            "start",
            "worker",
            "--provider",
            provider,
            "--model",
            model,
            "--bypass",
            "true",
            "--json",
        ],
        &[("PATH", &path)],
    );
    let receipt = out.json();
    assert!(
        ws.state_json_path().exists(),
        "worker launch failed: {receipt}"
    );
    let state = ws.read_state();
    let socket = Path::new(state["tmux_socket"].as_str().unwrap());
    ws.register_owned_tmux_socket(socket);
    let pane = state["teams"]["current"]["agents"]["worker"]["pane_id"]
        .as_str()
        .unwrap();
    assert_pane(
        &ws,
        socket,
        pane,
        expected,
        &format!("start exit={} {receipt}", out.exit_code),
    );
    if provider == "claude" && expected.is_empty() {
        assert_eq!(out.exit_code, 1, "{receipt}");
        assert_eq!(receipt["status"], "partial", "{receipt}");
        assert!(
            receipt["steps"][0]["error"]
                .as_str()
                .unwrap()
                .contains("non_composer"),
            "{receipt}"
        );
    } else {
        assert_eq!(out.exit_code, 0, "{receipt}");
        assert_eq!(receipt["ok"], true, "{receipt}");
    }
}

#[test]
fn worker_confirms_claude_2_1_354_folder_trust_and_reaches_composer() {
    worker("claude", CURRENT, b"\r");
}

#[test]
fn authorized_worker_moves_from_no_to_yes_before_confirming() {
    worker("claude", &no_selected(), b"\x1b[B\r");
}

#[test]
fn old_numbered_claude_trust_still_gets_one_enter() {
    worker("claude", OLD, b"\r");
}

#[test]
fn unrelated_permission_prompt_with_the_same_choices_gets_no_input() {
    worker(
        "claude",
        &CURRENT.replace("Trust this folder?", "Allow this command?"),
        b"",
    );
}

#[test]
fn copilot_does_not_answer_claudes_prompt() {
    worker("copilot", CURRENT, b"");
}

#[track_caller]
fn leader(prompt: &str, expected: &[u8]) {
    let ws = TestWorkspace::new("m69-leader");
    let path = install(&ws, "claude", prompt);
    let socket = ws.tmux_root.path().join("leader.sock");
    let out = Command::new("tmux")
        .env_clear()
        .env("HOME", ws.path())
        .env("PATH", path)
        .env("LANG", "en_US.UTF-8")
        .env("TMUX_TMPDIR", ws.tmux_root.path())
        .args(["-u", "-f", "/dev/null", "-S"])
        .arg(&socket)
        .args(["new-session", "-d", "-P", "-F", "#{pane_id}", "-c"])
        .arg(ws.path())
        .arg(ta_binary())
        .args([
            "claude",
            "--external-leader",
            "--",
            "--model",
            "claude-haiku-5-5",
            "--dangerously-skip-permissions",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "fixture: {out:?}");
    ws.register_owned_tmux_socket(&socket);
    let pane = String::from_utf8(out.stdout).unwrap();
    wait_for_or_panic(
        "leader startup observation",
        || ws.path().join("bin/observed").exists(),
        Duration::from_secs(35),
    );
    assert_pane(
        &ws,
        &socket,
        pane.trim(),
        expected,
        "claude --external-leader",
    );
}

#[test]
fn leader_confirms_only_the_selected_yes() {
    leader(&CURRENT.replace('❯', ">"), b"\r");
}

#[test]
fn leader_still_confirms_the_old_question_with_the_same_choices() {
    let old = CURRENT.replace(
        "Trust this folder?",
        "Is this a project you created or one you trust?",
    );
    leader(&old.replace('❯', ">"), b"\r");
}

#[test]
fn leader_does_not_override_a_selected_no() {
    leader(&no_selected(), b"");
}
