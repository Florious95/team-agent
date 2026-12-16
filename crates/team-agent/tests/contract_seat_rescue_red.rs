//! Contract seats join the delayed-submit rescue. A send that the contract executor typed (one
//! paste, one Enter) without seeing the seat take it in (`accepted` not `true`) registers one
//! follow-up and its receipt says `rescue: "scheduled"`; about 90 s later the follow-up reads the
//! seat's own composer and, when the message still sits there unsubmitted on an idle seat, presses
//! exactly one Enter and never retypes it. A mailbox send registers nothing.
//!
//! Fixture: the served contract seat lab in `support/contract_tui.rs`. Its stand-in Codex TUI, when
//! busy, keeps a pasted message in its composer and ignores Enter, until Ctrl-G ends the turn. Sends
//! go through the shipped `team-agent send`, so the rescue runs in the workspace's own runtime.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{Composer, History, Lab, TEAM};
use serde_json::{json, Value};
use std::process::Command;
use std::time::{Duration, Instant};

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

/// One check at about 90 s and one conclusion within 120 s, plus CLI and scheduling slack.
const CONCLUSION_BUDGET: Duration = Duration::from_secs(140);
const TASK: &str = "Compute 6 * 7 and reply to the leader.";

fn cli(lab: &Lab, args: &[&str]) -> Value {
    // Hermetic: only the lab's PATH (with its `codex` wrapper) and HOME, plus toolchain basics.
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    command.env_clear();
    for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let output = command
        .env("HOME", std::env::var_os("HOME").expect("the lab sets HOME"))
        .args(args)
        .args(["--workspace", lab.cwd.path.to_str().unwrap(), "--team", TEAM, "--json"])
        .current_dir(&lab.root)
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        json!({"unparsed_stdout": String::from_utf8_lossy(&output.stdout), "stderr": String::from_utf8_lossy(&output.stderr)})
    })
}

fn send(lab: &Lab, mailbox: bool) -> Value {
    let mut args = vec!["send", "--detail", contract_tui::SEAT, TASK];
    if mailbox {
        args.push("--mailbox");
    }
    cli(lab, &args)
}

/// The `rescue` value the seat's inbox shows for `message_id`.
fn rescue(lab: &Lab, message_id: &str) -> Option<String> {
    let inbox = cli(lab, &["inbox", contract_tui::SEAT, "-n", "50"]);
    inbox["messages"].as_array()?.iter().find(|record| record.to_string().contains(message_id))?["rescue"]
        .as_str()
        .map(str::to_owned)
}

fn enters_after_paste(lab: &Lab) -> usize {
    let inputs = lab.inputs();
    inputs.rsplit_once("\x1b[201~").map_or(0, |(_, rest)| rest.matches('\r').count())
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_an_unconfirmed_contract_send_registers_one_rescue() {
    let lab = Lab::served("scheduled", Composer::Busy, History::Worked);
    let receipt = send(&lab, false);
    assert!(
        receipt["route"] == json!("contract_executor") && receipt["accepted"].is_null() && receipt["rescue"] == json!("scheduled"),
        "a contract-seat send the executor did not see accepted registers one follow-up: {}",
        lab.evidence(&receipt)
    );
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_a_message_left_in_an_idle_contract_composer_gets_exactly_one_later_enter() {
    one_later_enter(&Lab::served("submit", Composer::Busy, History::Worked));
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_on_the_earlier_codex_layout_a_message_left_in_an_idle_composer_also_gets_one_later_enter() {
    let lab = Lab::served("submit-older", Composer::Busy, History::Worked);
    std::fs::write(lab.state.join("older-layout"), b"").unwrap();
    one_later_enter(&lab);
}

/// Send to a busy seat, end its turn with the message still in the composer, and expect one
/// later Enter within the conclusion budget, with no retyping.
fn one_later_enter(lab: &Lab) {
    let started = Instant::now();
    let receipt = send(lab, false);
    assert_eq!(receipt["rescue"], json!("scheduled"), "{}", lab.evidence(&receipt));
    let message_id = receipt["message_id"].as_str().unwrap().to_owned();
    assert_eq!(enters_after_paste(lab), 1, "the executor pressed one Enter, which the busy seat ignored: {}", lab.evidence(&receipt));
    // The turn ends; the message is still in the composer, unsubmitted.
    lab.server.ok(&["send-keys", "-t", &lab.pane, "C-g"]);
    let mut verdict = None;
    while started.elapsed() < CONCLUSION_BUDGET {
        verdict = rescue(lab, &message_id);
        if verdict.as_deref().is_some_and(|value| value != "scheduled") {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    assert_eq!(verdict.as_deref(), Some("submitted"), "one later submit within 120 s: {}", lab.evidence(&receipt));
    assert_eq!(enters_after_paste(lab), 2, "exactly one more Enter: {}", lab.evidence(&receipt));
    assert_eq!(lab.inputs().matches("\x1b[200~").count(), 1, "never retyped: {}", lab.evidence(&receipt));
}

#[test]
fn g_a_mailbox_send_to_a_contract_seat_registers_nothing() {
    let lab = Lab::served("mailbox", Composer::Ready, History::Worked);
    let receipt = send(&lab, true);
    assert!(receipt["stored"] == json!(true) && receipt.get("rescue").is_none(), "{receipt}");
}
