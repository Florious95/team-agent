//! Status for a contract seat whose pane is gone. When the seat's recorded tmux endpoint still
//! answers but no longer holds the seat's pane (its window was killed), `status` reads the node as
//! `unknown` with `observation_reason` `pane_missing` and names `restart` as the next step, the same
//! verdict doctor gives for that seat. It never reads `native_runtime_not_ready` and never asks to
//! wait for startup convergence. The seat's `contract_seats` entry is `null`. A seat whose pane is
//! present never reads `pane_missing`, and a stopped seat (whose pane is gone by design) still reads
//! `stopped`.
//!
//! Fixture: the contract seat lab in `support/contract_tui.rs` (a real tmux server holding the
//! team session with the seat's window and a second window, a stand-in Codex TUI in the seat's
//! pane, the committed native startup), plus the seat's role snapshot that a live launch writes, so
//! the native seat projection answers as it does for a live seat.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{Composer, History, Lab, SEAT, TEAM};
use serde_json::{json, Value};
use team_agent::cli::{cmd_status_for_team, CmdOutput, StatusArgs};
use team_agent::contract_runtime::{backend::root_for, config::RoleConfig, prompt::Prompt};
use team_agent_contract::contract::types::{ProviderId, SeatId};
use team_agent_contract::orchestration::store::{ProjectionStore, SeatStatus};

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

/// The lab with the role snapshot a live launch writes for its seat's first instance.
fn lab(label: &str) -> Lab {
    let lab = Lab::new(label, Composer::Ready, History::None);
    let text = "Worker.".to_string();
    let role = RoleConfig {
        id: SeatId::new(SEAT).unwrap(),
        provider: ProviderId::new("codex_tui").unwrap(),
        source: lab.root.join(".team").join(TEAM).join("agents").join(format!("{SEAT}.md")),
        role: "Worker".into(),
        model: "first-model".into(),
        effort: None,
        bypass: false,
        cli_args: vec![],
        body: text.clone(),
        prompt: Prompt { sha256: team_agent_contract::host::digest(text.as_bytes()), text, sources: vec![] },
    };
    let path = root_for(&lab.cwd.path, &lab.binding.scope).join(format!("role-{SEAT}-instance-first.json"));
    std::fs::write(path, serde_json::to_vec(&role).unwrap()).unwrap();
    lab
}

fn status(lab: &Lab, json_out: bool) -> CmdOutput {
    let args = StatusArgs {
        agent: None,
        workspace: lab.cwd.path.clone(),
        detail: json_out,
        summary: false,
        json: json_out,
        team: Some(TEAM.into()),
    };
    cmd_status_for_team(&args, Some(TEAM)).expect("status answers").output
}

fn status_json(lab: &Lab) -> Value {
    match status(lab, true) {
        CmdOutput::Json(value) => value,
        CmdOutput::Human(text) => panic!("status --json printed text: {text}"),
    }
}

fn seat_node(value: &Value) -> Value {
    value["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["name"] == json!(SEAT)))
        .cloned()
        .unwrap_or_else(|| panic!("status lists the seat: {value}"))
}

/// Kill the seat's window; the team session's second window keeps the endpoint answering.
fn kill_seat_window(lab: &Lab) {
    lab.server.ok(&["kill-window", "-t", &lab.pane]);
    contract_tui::wait_for("the seat's pane to leave its server", || !lab.server.panes().contains(&lab.pane));
    assert!(lab.server.run(&["list-panes", "-a"]).status.success(), "fixture: the endpoint still answers");
}

fn restart_action(lab: &Lab) -> String {
    format!("team-agent restart '{SEAT}' --workspace '{}' --team '{TEAM}' --json", lab.cwd.path.display())
}

#[test]
fn r_a_contract_seat_whose_pane_is_gone_reads_pane_missing_with_a_restart_step() {
    let lab = lab("pane-gone");
    kill_seat_window(&lab);
    let value = status_json(&lab);
    let node = seat_node(&value);
    assert_eq!(
        (
            node["runtime_status"].clone(),
            node["activity"].clone(),
            node["health"].clone(),
            node["observation_reason"].clone(),
            node["next_action"].clone(),
        ),
        (json!("unknown"), json!("unknown"), json!("unknown"), json!("pane_missing"), json!(restart_action(&lab))),
        "a contract seat whose recorded endpoint answers without its pane reads unknown, pane_missing, \
         and names restart, as doctor does: {node}"
    );
    let text = node.to_string();
    assert!(
        !text.contains("native_runtime_not_ready") && !text.contains("convergence"),
        "never not-ready and never a wait for startup convergence: {node}"
    );
}

#[test]
fn r_a_contract_seat_whose_pane_is_gone_has_a_null_contract_seat_entry() {
    let lab = lab("pane-gone-seats");
    kill_seat_window(&lab);
    let value = status_json(&lab);
    let seats = value["contract_seats"].as_object().unwrap_or_else(|| panic!("contract_seats is present: {value}"));
    assert_eq!(seats.get(SEAT), Some(&Value::Null), "the seat whose pane is gone has a null entry: {value}");
}

#[test]
fn r_the_human_status_names_pane_missing_and_restart() {
    let lab = lab("pane-gone-human");
    kill_seat_window(&lab);
    let text = match status(&lab, false) {
        CmdOutput::Human(text) => text,
        CmdOutput::Json(value) => panic!("human status printed JSON: {value}"),
    };
    let line = format!("observation {SEAT}: pane_missing; next_action: {}", restart_action(&lab));
    assert!(text.lines().any(|candidate| candidate == line), "human status carries `{line}`:\n{text}");
}

#[test]
fn g_a_contract_seat_whose_pane_is_present_never_reads_pane_missing() {
    let lab = lab("pane-present");
    let node = seat_node(&status_json(&lab));
    assert_ne!(node["observation_reason"], json!("native_authority_missing"), "fixture: the seat projection answers: {node}");
    assert_ne!(node["observation_reason"], json!("pane_missing"), "{node}");
    assert!(!node["next_action"].as_str().unwrap_or_default().starts_with("team-agent restart"), "{node}");
}

#[test]
fn g_a_stopped_contract_seat_whose_pane_is_gone_still_reads_stopped() {
    let lab = lab("stopped");
    let mut seat = lab.seat().expect("fixture: the seat's native record");
    seat.status = SeatStatus::Stopped;
    ProjectionStore::open(&lab.binding.transport_root, lab.binding.scope.clone(), &lab.binding.endpoint)
        .unwrap()
        .fixture_put_seat(&seat)
        .unwrap();
    kill_seat_window(&lab);
    let node = seat_node(&status_json(&lab));
    assert_eq!(
        (node["runtime_status"].clone(), node["observation_reason"].clone()),
        (json!("stopped"), Value::Null),
        "a stopped contract seat has no pane by design; it reads stopped, never pane_missing: {node}"
    );
}
