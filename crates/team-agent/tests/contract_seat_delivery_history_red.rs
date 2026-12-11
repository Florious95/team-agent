//! Delivery history of a contract seat, recorded where `team-agent send` and `report_result` really
//! deliver. Once a business message has been physically delivered to a seat, its row records
//! `first_send_at`; once the seat has reported a result, its row records `last_result_at`; exactly
//! like a legacy seat's row, and even while its native session is still unbound. Restart decisions
//! read that history: a contract seat that has worked must carry it, or `--session preserve`
//! cannot tell it apart from a seat that never worked. A message that is only stored, never
//! delivered, is no history.
//!
//! Fixture: the contract seat lab in `support/contract_tui.rs` (a real tmux server, a stand-in Codex
//! TUI in the seat's pane, the committed native startup with no bound session), with no history
//! in the seat's framework row.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{Composer, History, Lab};
use serde_json::{json, Value};

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

const TASK: &str = "Compute 6 * 7 and reply to the leader.";

fn stamped(row: &Value, key: &str) -> bool {
    row[key].as_str().is_some_and(|stamp| !stamp.is_empty())
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "physical Codex input requires its macOS profile")]
fn r_a_business_message_delivered_to_an_unbound_contract_seat_records_its_first_send() {
    let lab = Lab::served("send", Composer::Ready, History::None);
    let receipt = lab.send(TASK, false);
    let rows = lab.rows();
    assert!(
        receipt["ok"] == json!(true) && receipt["delivery"] == json!("physical") && lab.inputs().contains("Compute 6 * 7"),
        "fixture: the business message must reach the seat's pane physically; receipt={receipt} rows={rows:?}"
    );
    assert!(!rows.is_empty(), "the seat keeps its framework row; receipt={receipt}");
    for (copy, row) in &rows {
        assert!(
            stamped(row, "first_send_at"),
            "delivery history contract: once a business message has been physically delivered to a contract \
             seat, its row ({copy}) records `first_send_at`, like a legacy seat's row, even while its native \
             session is unbound; receipt={receipt} row={row}"
        );
        assert!(row["session_id"].is_null(), "recording history never invents a session; row ({copy})={row}");
    }
}

#[test]
fn r_b_a_result_reported_by_an_unbound_contract_seat_records_its_last_result() {
    let lab = Lab::new("report", Composer::Ready, History::None);
    let receipt = lab.report("6 * 7 = 42");
    let rows = lab.rows();
    assert!(receipt["stored"] == json!(true), "fixture: the result must be stored durably; receipt={receipt} rows={rows:?}");
    assert!(!rows.is_empty(), "the seat keeps its framework row; receipt={receipt}");
    for (copy, row) in &rows {
        assert!(
            stamped(row, "last_result_at"),
            "delivery history contract: once a contract seat has reported a result, its row ({copy}) records \
             `last_result_at`, even while its native session is unbound; receipt={receipt} row={row}"
        );
        assert!(row["session_id"].is_null(), "recording history never invents a session; row ({copy})={row}");
    }
}

#[test]
fn g_a_message_only_stored_in_the_mailbox_records_no_history() {
    let lab = Lab::new("mailbox", Composer::Ready, History::None);
    let receipt = lab.send(TASK, true);
    let rows = lab.rows();
    assert!(
        receipt["stored"] == json!(true) && receipt["delivery"] != json!("physical") && !lab.inputs().contains("Compute 6 * 7"),
        "fixture: a mailbox send stores the message and types nothing; receipt={receipt} rows={rows:?}"
    );
    for (copy, row) in &rows {
        assert!(
            !stamped(row, "first_send_at") && !stamped(row, "last_result_at"),
            "delivery history contract: physical delivery is the history boundary, not inbox storage; \
             row ({copy})={row} receipt={receipt}"
        );
    }
}
