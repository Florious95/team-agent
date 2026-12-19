//! A message to a contract seat is typed by the shared contract executor, not by the direct-paste
//! path. The receipt says `route: "contract_executor"`; the pane receives exactly one bracketed
//! paste and one Enter, busy or idle (`codex_tui` queues natively, so busy never adds a key, waits
//! or refuses); a seat whose Team tool server has not answered `initialize` and `tools/list` gets
//! nothing typed and a `target_not_ready` receipt with the message kept in the inbox; a Codex
//! first business message carries no prompt (its role is a launch argument). Legacy and leader
//! receipts carry no `route`.
//!
//! Fixture: the contract seat lab in `support/contract_tui.rs` (a real private tmux server and a
//! stand-in Codex TUI in the seat's pane). In served mode the pane process starts the shipped
//! `team-agent contract-mcp` as its own child, which completes `initialize` and `tools/list`; the
//! seat's native session stays unbound, as after a live start whose session observation is deferred.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{Composer, History, Lab};
use serde_json::{json, Value};
use team_agent_contract::orchestration::store::ProjectionStore;

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

const TASK: &str = "Compute 6 * 7 and reply to the leader.";
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

/// (bracketed pastes typed, the bytes typed after the last paste ended).
fn typed(lab: &Lab) -> (usize, String) {
    let inputs = lab.inputs();
    let pastes = inputs.matches(PASTE_START).count();
    let after = inputs.rsplit_once(PASTE_END).map(|(_, rest)| rest.to_owned()).unwrap_or_default();
    (pastes, after)
}

fn assert_one_paste_one_enter(lab: &Lab, receipt: &Value) {
    let (pastes, after) = typed(lab);
    assert_eq!(
        (pastes, after.as_str()),
        (1, "\r"),
        "one bracketed paste and exactly one Enter, nothing else: {}",
        lab.evidence(receipt)
    );
    assert!(lab.inputs().contains("Compute 6 * 7"), "{}", lab.evidence(receipt));
}

fn never_busy_refused(lab: &Lab, receipt: &Value) {
    let text = receipt.to_string();
    assert!(
        !text.contains("recipient_busy") && !text.contains("busy:"),
        "a busy seat is never a refusal or a deferral: {}",
        lab.evidence(receipt)
    );
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_send_to_a_contract_seat_goes_through_the_contract_executor() {
    let lab = Lab::served("route", Composer::Ready, History::Worked);
    let receipt = lab.send(TASK, false);
    assert!(
        receipt["route"] == json!("contract_executor")
            && receipt["delivery"] == json!("physical")
            && (receipt["accepted"] == json!(true) || receipt["accepted"].is_null()),
        "the contract executor typed it: route contract_executor, delivery physical, accepted true or null; {}",
        lab.evidence(&receipt)
    );
    assert_one_paste_one_enter(&lab, &receipt);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn g_send_to_a_ready_contract_seat_is_one_paste_and_one_enter() {
    let lab = Lab::served("idle", Composer::Ready, History::Worked);
    let receipt = lab.send(TASK, false);
    assert_one_paste_one_enter(&lab, &receipt);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_busy_contract_seat_is_typed_into_with_one_enter_and_never_refused() {
    let lab = Lab::served("busy", Composer::Busy, History::Worked);
    let receipt = lab.send(TASK, false);
    assert_eq!(receipt["route"], json!("contract_executor"), "{}", lab.evidence(&receipt));
    assert_one_paste_one_enter(&lab, &receipt);
    never_busy_refused(&lab, &receipt);
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_seat_whose_tool_server_never_answered_gets_nothing_typed() {
    let lab = Lab::new("not-ready", Composer::Ready, History::Worked);
    let receipt = lab.send(TASK, false);
    let error = receipt["delivery_error"].as_str().unwrap_or_default();
    assert!(
        receipt["route"] == json!("contract_executor")
            && error.starts_with("target_not_ready: team tools not loaded; message is safe in inbox"),
        "no initialize/tools-list on the seat's connection: target_not_ready; {}",
        lab.evidence(&receipt)
    );
    assert_eq!(typed(&lab).0, 0, "zero keys: {}", lab.evidence(&receipt));
    assert_eq!(receipt["stored"], json!(true), "the message stays in the inbox: {receipt}");
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "physical Codex input requires its macOS profile"
)]
fn r_codex_first_business_message_is_typed_without_any_prompt() {
    // W30: codex_tui carries its role as a launch argument, so the first business
    // message of a generation is an ordinary message: never gated on, nor prefixed by, a prompt.
    let lab = Lab::served("first", Composer::Ready, History::None);
    let mut seat = lab.seat().unwrap();
    seat.bootstrap_used = false;
    let mut store = ProjectionStore::open(&lab.binding.transport_root, lab.binding.scope.clone(), &lab.binding.endpoint).unwrap();
    store.fixture_put_seat(&seat).unwrap();
    drop(store);
    let receipt = lab.send(TASK, false);
    assert!(
        !receipt
            .to_string()
            .contains("first_business_prompt_unverified"),
        "a codex_tui first message needs no prompt receipt: {}",
        lab.evidence(&receipt)
    );
    assert_eq!(
        receipt["route"],
        json!("contract_executor"),
        "{}",
        lab.evidence(&receipt)
    );
    assert_one_paste_one_enter(&lab, &receipt);
    assert!(
        !lab.inputs().contains("Team Agent instruction layer")
            && !lab.inputs().contains("You are Team Agent worker"),
        "no role or worker prompt is typed into the conversation: {}",
        lab.evidence(&receipt)
    );
}

#[test]
fn g_a_seat_result_to_the_leader_carries_no_route() {
    let lab = Lab::served("leader", Composer::Ready, History::Worked);
    let receipt = lab.report("6 * 7 = 42");
    assert!(receipt.get("route").is_none(), "leader receipts are unchanged: {receipt}");
}
