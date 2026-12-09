//! A contract seat whose startup committed with its session observation deferred is observed
//! again before any restart decision that needs its session (capture first): while its composer
//! shows ready, the restart types the provider's own session inspection, binds the session the
//! seat really holds, and resumes that session. It never decides `restart_mode: fresh` for a seat
//! whose session it could still observe, and it never types the inspection into a composer that
//! is not ready.
//!
//! Fixture: the contract seat lab in `support/contract_tui.rs` (a real tmux server, a stand-in Codex
//! TUI in the seat's pane, the committed native startup with its observation deferred), with the
//! seat's history recorded in its framework row.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{Composer, History, Lab, FRESH, OWN, SEAT};
use serde_json::json;
use team_agent_contract::host::process::{sample_process, ProcessState};

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

#[test]
// Contract TUI input profiles are declared for macOS only; elsewhere the launch refuses with ProfileUnavailable.
#[cfg_attr(not(target_os = "macos"), ignore = "contract TUI input profiles are declared for macOS only")]
fn r_preserve_restart_observes_a_deferred_seat_again_and_resumes_the_session_it_holds() {
    let lab = Lab::new("ready", Composer::Ready, History::Worked);
    let receipt = lab.restart();
    let evidence = lab.evidence(&receipt);
    let agents = receipt["agents"].as_array().cloned().unwrap_or_default();
    assert!(
        receipt["ok"] == json!(true)
            && agents.len() == 1
            && agents[0]["agent_id"] == json!(SEAT)
            && agents[0]["restart_mode"] == json!("resumed")
            && agents[0]["session_id"] == json!(OWN),
        "restart capture-first contract: a seat with history whose startup observation was deferred is observed \
         again before the decision while its composer shows ready, so `--session preserve` resumes the session \
         it holds ({OWN}): ok, restart_mode resumed, session_id {OWN}; never restart_mode fresh with a new \
         native session; {evidence}"
    );
    let current = lab.seat().expect("the restarted seat");
    assert_eq!(
        current.session.as_ref().map(|binding| binding.native_session.as_str().to_owned()).as_deref(),
        Some(OWN),
        "restart capture-first contract: the new generation is bound to the session the seat held; {evidence}"
    );
    assert!(
        current.identity.generation.0 == 2 && !std::fs::read_to_string(lab.state.join("launches.log")).unwrap().contains(FRESH),
        "restart capture-first contract: exactly one new generation, and no fresh native session is ever launched; \
         {evidence}"
    );
}

#[test]
fn g_a_deferred_seat_whose_composer_is_not_ready_is_never_typed_into_and_keeps_its_pane() {
    let lab = Lab::new("busy", Composer::Busy, History::Worked);
    let receipt = lab.restart();
    let evidence = lab.evidence(&receipt);
    assert!(
        !lab.inputs().contains("/status"),
        "seat lifecycle contract: the session inspection is never typed into a composer that is not ready; {evidence}"
    );
    assert!(receipt["ok"] != json!(true), "a seat that cannot be observed is not restarted as if it could; {evidence}");
    let panes = lab.server.panes();
    assert!(
        panes.lines().any(|line| line == format!("{SEAT} {} {} 0", lab.pane, lab.pid))
            && sample_process(&lab.process) == ProcessState::Alive,
        "the seat's pane and process are unchanged; {evidence}"
    );
    assert_eq!(
        lab.seat().map(|seat| seat.identity.generation.0),
        Some(1),
        "no new generation was created; {evidence}"
    );
}
