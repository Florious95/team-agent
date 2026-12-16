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

#[cfg(target_os = "macos")]
mod bare {
    use super::*;
    use contract_tui::{wait_for, SEAT, SESSION, TEAM};
    use std::{env, fs, process::Command};

    fn compact(lab: &Lab) -> Value {
        // A regression must not start a delayed-submit runtime on the test host.
        let output = Command::new("sandbox-exec")
            .args(["-p", r#"(version 1)(allow default)
                (deny network* (remote ip "*:*") (local ip "*:*"))
                (deny file-read* file-write* (regex #"/ta-agenda-"))
                (deny process-exec (regex #"/launchctl$"))"#])
            .arg(env!("CARGO_BIN_EXE_team-agent"))
            .args(["send", "--detail", SEAT, "/compact", "--bare", "--team", TEAM, "--json"])
            .current_dir(&lab.root)
            .env_clear()
            .env("HOME", lab.root.join("home"))
            .env("TMPDIR", &lab.root)
            .env("PATH", env::var_os("PATH").unwrap())
            .output()
            .unwrap();
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
        assert_eq!(receipt["framing"], "bare", "{receipt}");
        receipt
    }

    fn no_business_history(lab: &Lab) -> bool {
        let rows = lab.rows();
        !rows.is_empty() && rows.iter().all(|(_, row)| {
            row["first_send_at"].is_null() && row["session_id"].is_null() && row["task_prompt_delivered"] != true
        })
    }

    fn check_idle(lab: &Lab) {
        let receipt = compact(lab);
        assert!(receipt["ok"] == true && receipt["delivery"] == "physical", "{receipt}");
        wait_for("Enter in the raw PTY input", || lab.inputs().contains('\r'));
        let input = fs::read(lab.state.join(format!("input-{}.log", lab.pid))).unwrap();
        let untouched = no_business_history(lab);
        assert!(
            input == b"/compact\r" && untouched && receipt.get("accepted") == Some(&Value::Null)
                && receipt["session_binding"] == "not_reobserved" && receipt["rescue"].is_null()
                && receipt["submission_state_error"].is_null(),
            "expected only /compact + Enter: input={:?} history_untouched={untouched} receipt={receipt}",
            String::from_utf8_lossy(&input)
        );
    }

    #[test]
    fn contract_codex_raw_input_is_not_business_history() {
        check_idle(&Lab::served("bare-new", Composer::Ready, History::None));
    }

    #[test]
    fn busy_contract_codex_refuses_bare_without_rescue() {
        let lab = Lab::served("bare-busy", Composer::Busy, History::None);
        let receipt = compact(&lab);
        let input = lab.inputs();
        let untouched = no_business_history(&lab);
        assert!(
            receipt["ok"] == false && receipt["live"] == false && input.is_empty() && untouched
                && receipt["rescue"].is_null() && receipt["submission_state_error"].is_null(),
            "busy composer must get no input or rescue: input={input:?} history_untouched={untouched} receipt={receipt}"
        );
    }

    #[test]
    fn legacy_codex_raw_input_is_not_business_history() {
        let lab = Lab::new("bare-old", Composer::Ready, History::None);
        // Keep the same TUI and owned tmux session, but publish only a legacy seat.
        let session = format!("team-{}-{TEAM}", team_agent::tmux_backend::workspace_short_hash_pub(&lab.root));
        lab.server.ok(&["rename-session", "-t", SESSION, &session]);
        let runtime = lab.root.join(".team/runtime");
        fs::remove_dir_all(runtime.join("contract")).unwrap();
        let state = runtime.join("state.json");
        let mut team: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        team["session_name"] = json!(session);
        team["agents"][SEAT] = json!({
            "provider": "codex", "status": "running", "pane_id": lab.pane, "pane_pid": lab.pid,
            "tmux_endpoint": lab.server.socket
        });
        team.as_object_mut().unwrap().remove("teams");
        team["teams"] = json!({ TEAM: team });
        fs::write(state, serde_json::to_vec(&team).unwrap()).unwrap();
        check_idle(&lab);
    }
}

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
