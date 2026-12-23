//! M45: the send receipt when the input box is scrolled.
//!
//! agy: a contract seat on a real private tmux server (`support/contract_tui.rs`), its pane running
//! this file's stand-in agy TUI. A brief that scrolls the box is submitted with one Enter. A box that
//! already holds input gets nothing typed. The receipt keeps the `non_composer:` machine prefix (the
//! stored-only, no-retry contract matches it) and the words after it say that the composer holds
//! unsubmitted text.
//!
//! Claude: `provider: claude` is not a contract seat; its sends take the direct paste path, which
//! has its own check between the paste and the Enter. A synthetic tmux draws Claude Code 2.1.354,
//! whose scrolled box hides `❯` and counts the hidden rows in its top border.
//!
//! `r_*` cases are RED before the fix; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use contract_tui::{Composer, History, Lab};
use serde_json::{json, Value};
use std::io::{Read, Write};
use team_agent_contract::contract::types::ProviderId;
use team_agent_contract::orchestration::store::ProjectionStore;
use team_agent_contract::providers::agy;

/// Rows a scrolled box still shows.
const VISIBLE: usize = 8;

fn brief(rows: usize) -> String {
    (1..=rows).map(|n| format!("{n}. check item {n} and note the result")).collect::<Vec<_>>().join("\n")
}

// ------------------------------------------------------------------------------------------- agy

fn agy_screen(history: &str, above: &str, input: &str) -> String {
    let rule = "─".repeat(120);
    format!("                Antigravity CLI 1.5.22\n\n{history}\n\n{above}\n{rule}\n{input}\n{rule}\nteam-agent-seat fixture session=\n")
}

fn agy_scrolled(hidden: usize, tail: &[&str]) -> String {
    agy_screen("", "", &format!("> ↑ {hidden} more lines\n  {}", tail.join("\n  ")))
}

/// Not a test of its own: the pane process of the lab, which starts it by this name. Without the
/// lab's operands it returns at once. It shows the `screen` file once the test has written it, then
/// shows a paste as a scrolled box and Enter as a submitted turn, and records every byte.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    let args: Vec<String> = std::env::args().collect();
    let Some(split) = args.iter().position(|arg| arg == "--") else { return };
    let Some(state) = args.get(split + 1).map(std::path::PathBuf::from) else { return };
    if !state.join("lab").is_file() {
        return;
    }
    let draw = |text: &str| {
        let mut out = std::io::stdout().lock();
        write!(out, "\x1b[?2004h\x1b[2J\x1b[H{}", text.trim_end().replace('\n', "\r\n")).unwrap();
        out.flush().unwrap();
    };
    let _ = std::process::Command::new("stty").args(["raw", "-echo"]).status();
    draw("› starting"); // the lab waits for this glyph
    let screen = loop {
        match std::fs::read_to_string(state.join("screen")) {
            Ok(text) if text.ends_with('\n') => break text,
            _ => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    };
    draw(&screen);
    let mut log = std::fs::File::create(state.join(format!("input-{}.log", std::process::id()))).unwrap();
    let (mut input, mut buffer) = (Vec::new(), [0u8; 4096]);
    loop {
        let read = match std::io::stdin().read(&mut buffer) {
            Ok(0) | Err(_) => std::process::exit(0),
            Ok(read) => read,
        };
        log.write_all(&buffer[..read]).unwrap();
        input.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&input).replace("\x1b[200~", "");
        let Some((pasted, after)) = text.split_once("\x1b[201~") else { continue };
        let pasted = pasted.replace('\r', "\n");
        let rows: Vec<&str> = pasted.lines().collect();
        if after.contains('\r') {
            draw(&agy_screen(&format!("> {}", rows.join("\n  ")), "✻  Generating...", ">"));
        } else {
            let hidden = rows.len().saturating_sub(VISIBLE);
            draw(&agy_scrolled(hidden, &rows[hidden..]));
        }
    }
}

/// The lab's committed seat as an agy seat that has not had its first message, showing `screen`.
fn agy_lab(label: &str, screen: &str) -> Lab {
    let lab = Lab::new(label, Composer::Ready, History::None);
    let mut seat = lab.seat().unwrap();
    seat.provider = ProviderId::new(agy::ID).unwrap();
    seat.native.version = "1.5.22".into();
    seat.native.harness = "agy".into();
    seat.profile = agy::interaction::PROFILE.into();
    seat.server_key = agy::server_name(&seat.identity);
    seat.bootstrap_used = false; // agy loads its tool plugin on the first message
    let physical = seat.physical.as_mut().unwrap();
    physical.provider = seat.provider.clone();
    physical.native = seat.native.clone();
    let mut store = ProjectionStore::open(&lab.binding.transport_root, lab.binding.scope.clone(), &lab.binding.endpoint).unwrap();
    store.fixture_put_seat(&seat).unwrap();
    drop(store);
    let state = lab.root.join(".team/runtime/state.json");
    let rows = std::fs::read_to_string(&state).unwrap().replace("codex_tui", agy::ID);
    std::fs::write(&state, rows).unwrap();
    std::fs::write(lab.state.join("screen"), screen).unwrap();
    contract_tui::wait_for("the agy screen", || lab.server.capture(&lab.pane).contains("team-agent-seat fixture"));
    lab
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical agy input requires its macOS profile")]
fn r_agy_seat_gets_one_enter_for_a_brief_that_scrolls_its_box() {
    // The header, two blank rows and the token row surround the text.
    for hidden in [4, 12] {
        let lab = agy_lab("agy-own", &agy_screen("", "", ">"));
        let receipt = lab.send(&brief(hidden + VISIBLE - 4), false);
        let inputs = lab.inputs();
        assert_eq!(
            (inputs.matches("\x1b[200~").count(), inputs.rsplit_once("\x1b[201~").map(|(_, after)| after)),
            (1, Some("\r")),
            "one paste and one Enter with {hidden} rows scrolled away: {}",
            lab.evidence(&receipt)
        );
        assert_eq!(
            (&receipt["route"], &receipt["delivery"]),
            (&json!("contract_executor"), &json!("physical")),
            "{}",
            lab.evidence(&receipt)
        );
    }
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical agy input requires its macOS profile")]
fn r_agy_seat_holding_unsubmitted_input_is_refused_as_such() {
    let old = ["8. check item 8", "", "[team-agent-token:an-older-message]"];
    let human = ["and keep the old tests", "then show me the diff"];
    for (what, screen) in [
        ("an older message left in a scrolled box", agy_scrolled(4, &old)),
        ("a human's draft in a scrolled box", agy_scrolled(12, &human)),
        ("a human's one-line draft", agy_screen("", "", "> please wait for me")),
    ] {
        let lab = agy_lab("agy-held", &screen);
        let receipt = lab.send("Compute 6 * 7.", false);
        assert_eq!(lab.inputs(), "", "{what}: nothing is typed: {}", lab.evidence(&receipt));
        assert_eq!(receipt["stored"], json!(true), "{what}: the message stays in the inbox: {receipt}");
        let error = receipt["delivery_error"].as_str().unwrap_or_default();
        let words = error.strip_prefix("non_composer:").unwrap_or_default().to_lowercase();
        assert!(
            words.contains("composer") && ["unsubmitted", "unsent", "draft"].iter().any(|word| words.contains(word)),
            "{what}: after the machine prefix, the refusal says the composer holds unsubmitted content: {}",
            lab.evidence(&receipt)
        );
    }
}

// ---------------------------------------------------------------------------- Claude, direct path

/// Draws Claude from the bytes it is given. `AFTER` picks the screen that follows the paste;
/// `held` is a box already scrolled by a human's draft before it. `NAME` ends the top border.
/// Enter is recorded and refused, so no later follow-up runs against this fixture.
const CLAUDE_TMUX: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
root = pathlib.Path(os.environ['M45_ROOT'])
hidden, after, name = int(os.environ['M45_HIDDEN']), os.environ['M45_AFTER'], os.environ['M45_NAME']
args = sys.argv[1:]
action = args[2] if args[0] in ('-S', '-L') else args[0]
with (root / 'trace.jsonl').open('a') as log:
    log.write(json.dumps([action, *args]) + '\n')
rule = '─' * 80
def show(mark, rows):
    top = mark + '─' * (80 - len(mark) - len(name)) + name
    print('\n'.join(['Claude Code v2.1.354', '', top, *rows, rule, '  ? for shortcuts']))
if action == 'display-message':
    print('0' if args[-1] == '#{pane_in_mode}' else '0|1|2|' + str(root / 'tmux.sock') + '|')
elif action == 'load-buffer':
    (root / 'buffer').write_bytes(sys.stdin.buffer.read())
elif action == 'paste-buffer':
    (root / 'pasted').touch()
elif action == 'capture-pane':
    if after != 'held' and not (root / 'pasted').exists():
        show('', ['❯ '])
    else:
        rows = [] if after == 'held' else (root / 'buffer').read_text().split('\n')[hidden:]
        if after in ('other', 'held'):
            rows = ['and keep the old tests', 'then show me the diff']
        elif after == 'dialog':
            rows += ['', 'Do you want to proceed?', '❯ 1. Yes', '  2. No', '', 'Esc to cancel']
        show('─── ↑ %d more ' % hidden, ['  ' + row if row else '' for row in rows])
elif action == 'send-keys':
    sys.exit(1)
"#;

/// The right end of the top border on a seat started with `--name m45-test`; with `↑ 4 more` this
/// draws the border seen live.
const NAMED: &str = " m45-test ─";

/// One `team-agent send` to a `provider: claude` seat: (pastes, send-keys calls, diagnostic).
fn send_to_claude(hidden: usize, after: &str, name: &str) -> (usize, Vec<Value>, String) {
    let workspace = temp_workspace::TempWorkspace::new("m45-claude", after);
    let root = workspace.path();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
    contract_tui::write_executable(&root.join("bin/tmux"), CLAUDE_TMUX);
    std::fs::write(
        root.join(".team/runtime/state.json"),
        serde_json::to_vec(&json!({"team_key": "alpha", "agents": {"clauder": {
            "provider": "claude", "status": "running", "pane_id": "%7", "native_endpoint": "synthetic-m45"}}}))
        .unwrap(),
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(root.join("bin")).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_team-agent"));
    command
        .args(["send", "--detail", "clauder", &brief(hidden + VISIBLE), "--team", "alpha", "--json"])
        .current_dir(root)
        .env("PATH", path)
        .env("HOME", root)
        .env("M45_ROOT", root)
        .env("M45_HIDDEN", hidden.to_string())
        .env("M45_AFTER", after)
        .env("M45_NAME", name);
    for key in ["TEAM_AGENT_ID", "TEAM_AGENT_OWNER_TEAM_ID", "TEAM_AGENT_AGENT_ID", "TEAM_AGENT_TEAM_ID", "TEAM_AGENT_WORKSPACE"] {
        command.env_remove(key);
    }
    let output = command.output().unwrap();
    let diagnostic = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    let calls: Vec<Value> = std::fs::read_to_string(root.join("trace.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let pastes = calls.iter().filter(|call| call[0] == "paste-buffer").count();
    (pastes, calls.into_iter().filter(|call| call[0] == "send-keys").collect(), diagnostic)
}

fn assert_claude_enter_once(hidden: usize, name: &str) {
    let (pastes, keys, diagnostic) = send_to_claude(hidden, "own", name);
    assert!(
        pastes == 1
            && keys.len() == 1
            && keys[0].as_array().unwrap().iter().filter(|arg| *arg == "Enter").count() == 1,
        "↑ {hidden} more{name}: one paste and one Enter, got {pastes} and {keys:?}; {diagnostic}"
    );
}

#[test]
fn r_claude_direct_send_presses_enter_once_when_its_brief_scrolls_the_box() {
    for hidden in [3, 6] {
        assert_claude_enter_once(hidden, "");
    }
}

#[test]
fn r_named_claude_direct_send_presses_enter_once_when_its_brief_scrolls_the_box() {
    assert_claude_enter_once(4, NAMED);
}

#[test]
fn g_claude_direct_send_presses_nothing_on_a_scrolled_box_that_is_not_its_paste() {
    for after in ["other", "dialog"] {
        for (hidden, name) in [(3, ""), (6, ""), (4, NAMED)] {
            let (pastes, keys, diagnostic) = send_to_claude(hidden, after, name);
            assert_eq!((pastes, keys), (1, vec![]), "{after}, ↑ {hidden} more{name}: no key; {diagnostic}");
        }
    }
}

/// The direct path may wait out its one-minute draft budget here before it refuses.
#[test]
fn g_named_claude_direct_send_types_nothing_into_a_box_already_holding_a_scrolled_draft() {
    let (pastes, keys, diagnostic) = send_to_claude(4, "held", NAMED);
    assert_eq!((pastes, keys), (0, vec![]), "a human's scrolled draft: no paste and no key; {diagnostic}");
}
