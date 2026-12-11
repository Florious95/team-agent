//! A contract seat whose startup committed with its session observation deferred is observed
//! again before any restart decision that needs its session (capture first): while its composer
//! shows ready, restart finds positive native session evidence without opening a dialog, binds the session the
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
    let screen = lab.server.capture(&lab.pane);
    let rule = "─".repeat(120);
    assert!(screen.contains(&format!("{rule}\n{}\n{rule}\n  {OWN}\n  ← for agents · ? for shortcuts", contract_tui::READY)),
        "preserve restart requires the complete live native footer: {screen}");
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
    assert!(!lab.inputs().contains("/status"), "restart or capture typed a status command into the seat");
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
#[cfg_attr(not(target_os = "macos"), ignore = "contract Codex input profile is declared for macOS")]
fn r_fresh_codex_start_leaves_the_composer_available_and_binds_only_its_own_session() {
    use team_agent::contract_runtime::{backend, config::RoleConfig, prompt::Prompt};
    use team_agent_contract::{contract::types::{ProviderId, SeatId}, host::digest};
    let lab = Lab::new("fresh", Composer::Ready, History::Worked);
    std::fs::write(lab.state.join("tabbed-status"), "").unwrap();
    let body = "Review proposed changes.";
    let role = RoleConfig {
        id: SeatId::new("reviewer").unwrap(), provider: ProviderId::new("codex_tui").unwrap(),
        source: lab.root.join(".team").join(contract_tui::TEAM).join("agents/reviewer.md"),
        role: "reviewer".into(), model: "first-model".into(), effort: None, bypass: false, body: body.into(),
        prompt: Prompt { text: body.into(), sha256: digest(body.as_bytes()), sources: vec![] },
    };
    std::fs::write(&role.source, body).unwrap();
    let (_, record) = backend::start(&lab.root, contract_tui::TEAM, &role, &[]).expect("fixture launches the fresh provider");
    let bytes = lab.inputs();
    assert!(!bytes.contains("/status"), "fresh startup typed /status and opened a composer-less dialog: {bytes:?}");
    let pane = &record.target.physical.as_ref().expect("new physical carrier").pane;
    assert!(lab.server.capture(pane).contains(contract_tui::READY), "fresh composer not available");
    assert_eq!(record.target.session.as_ref().map(|binding| binding.native_session.as_str()), Some(FRESH),
        "bind the fresh process's native session, never the existing worker in the same cwd: {:?}", record.failure);
}

#[test]
fn r_executed_start_distinguishes_role_from_task_in_cli_receipts() {
    let lab = Lab::new("note", Composer::Ready, History::Worked);
    for machine in [false, true] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_team-agent"));
        cmd.env_clear().current_dir(&lab.root).env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", lab.root.join("home")).env("TMPDIR", "/tmp")
            .args(["start", SEAT, "--team", contract_tui::TEAM, "--workspace"]).arg(&lab.root);
        if machine { cmd.arg("--json"); }
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        assert!(out.status.success(), "expected successful repeated start: {text} {}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("role") && text.contains("team-agent send")
            && (text.contains("no task") || text.contains("not sent") || text.contains("does not send") || text.contains("no message")),
            "the start receipt must distinguish the role from a task and name the separate send: {text}");
    }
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
