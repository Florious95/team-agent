//! M57: a seat whose stop timed out and whose CLI then exited reads as stopped, and doctor says
//! "pane missing" only about a pane it looked for and did not find. Every reading comes from the
//! shipped command against a real private tmux server.
//!
//! Fixture: the contract seat lab in `support/contract_tui.rs`, plus the operation and lease that a
//! timed-out stop leaves in the seat's native store. How a real stop gets there is not shown here;
//! the M57 end-to-end test covers that.
//!
//! Isolation from the real-machine environment: the lab sets a private HOME, and `ta()` strips every
//! TMUX* and TEAM_AGENT_* variable (TEAM_AGENT_WORKSPACE among them) before it runs the binary.
//!
//! `r_*` cases are RED on ef4e167a; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{wait_for, Composer, History, Lab, SEAT, TEAM};
use serde_json::{json, Value};
use std::process::Command;
use team_agent::contract_runtime::{backend::root_for, config::RoleConfig, prompt::Prompt};
use team_agent_contract::contract::{delivery::DeliveryEffect, types::*};
use team_agent_contract::host::process::{sample_process, ProcessState};
use team_agent_contract::orchestration::store::*;

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

/// The lab with the role snapshot and runtime spec a live launch writes.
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
    edit_rows(&lab, |row| {
        row["pane_pid"] = json!(lab.pid);
        row["pane_birth_identity"] = json!(lab.process.identity.birth_identity);
    });
    let spec = team_agent::compiler::compile_team(&lab.root.join(".team").join(TEAM)).unwrap();
    let path = team_agent::model::paths::runtime_spec_path(&lab.cwd.path, TEAM);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, team_agent::model::yaml::dumps(&spec)).unwrap();
    lab
}

/// Change both copies of the seat's row in the team's runtime state.
fn edit_rows(lab: &Lab, change: impl Fn(&mut Value)) {
    let mut state: Value = serde_json::from_slice(&std::fs::read(state_file(lab)).unwrap()).unwrap();
    for agents in ["/agents", &format!("/teams/{TEAM}/agents")] {
        change(&mut state.pointer_mut(agents).unwrap()[SEAT]);
    }
    std::fs::write(state_file(lab), serde_json::to_vec(&state).unwrap()).unwrap();
}

fn store(lab: &Lab) -> ProjectionStore {
    ProjectionStore::open(&lab.binding.transport_root, lab.binding.scope.clone(), &lab.binding.endpoint).unwrap()
}

/// What a lifecycle operation on this seat leaves when it ends with `outcome`.
fn operation(lab: &Lab, kind: TransactionKind, outcome: Outcome) -> OperationRecord {
    let settled = outcome == Outcome::Compensated;
    let operation = OperationRecord {
        id: OperationId::new("m57-operation").unwrap(),
        kind,
        target: lab.seat().unwrap(),
        parent: None,
        phase: Phase::F0Preflight,
        pending: match outcome {
            Outcome::NeedsRecovery => Some("compensating-stop".into()),
            Outcome::Running => Some("stop".into()),
            _ => None,
        },
        spawn_observation: None,
        native_launch: None,
        resources: vec![],
        effect: DeliveryEffect::NoEffect,
        outcome,
        preserved: vec![],
        failure: Some("graceful native exit not observed".into()),
        recovery_failure: None,
        stop_receipt: None,
    };
    let mut store = store(lab);
    store.fixture_put_operation(&operation).unwrap();
    store.fixture_set_lease(&operation.target.identity.seat, (!settled).then_some(&operation.id)).unwrap();
    operation
}

/// The seat's process ends and takes its pane along.
fn exit_with_pane(lab: &Lab) {
    lab.server.ok(&["kill-window", "-t", &lab.pane]);
    wait_for("the seat's process to end", || sample_process(&lab.process) == ProcessState::Exited);
    assert!(!lab.server.panes().contains(&format!("{} ", lab.pane)), "fixture: {}", lab.server.panes());
}

/// The seat's process ends and tmux keeps its dead pane.
fn exit_leaving_pane(lab: &Lab) {
    assert!(Command::new("kill").args(["-9", &lab.pid.to_string()]).status().unwrap().success());
    wait_for("the seat's process to end", || sample_process(&lab.process) == ProcessState::Exited);
    assert!(lab.server.panes().contains(&format!("{} ", lab.pane)), "fixture: {}", lab.server.panes());
}

/// Point the seat's record at another process identity, as the record of a reused PID reads.
fn record_process(lab: &Lab, change: impl Fn(&mut team_agent_contract::contract::probe::ProcessIdentity)) {
    let mut seat = lab.seat().unwrap();
    let target = seat.physical.as_mut().unwrap();
    change(&mut target.process.identity);
    seat.process = Some(target.process.identity.clone());
    store(lab).fixture_put_seat(&seat).unwrap();
}

fn ta(lab: &Lab, args: &[&str]) -> (Option<i32>, Value, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    for (key, _) in std::env::vars_os().filter(|(key, _)| {
        let key = key.to_string_lossy();
        key.starts_with("TMUX") || key.starts_with("TEAM_AGENT_")
    }) {
        command.env_remove(key);
    }
    let out = command
        .args(args)
        .args(["--workspace", lab.cwd.path.to_str().unwrap(), "--team", TEAM, "--json"])
        .current_dir(&lab.root)
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.code(), serde_json::from_slice(&out.stdout).unwrap_or(Value::Null), text)
}

fn node(lab: &Lab) -> Value {
    let (_, value, text) = ta(lab, &["status"]);
    let nodes = value["nodes"].as_array().unwrap_or_else(|| panic!("fixture: status: {text}"));
    nodes.iter().find(|node| node["name"] == SEAT).cloned().unwrap_or_else(|| panic!("fixture: status: {text}"))
}

fn doctor(lab: &Lab) -> Value {
    let (_, value, text) = ta(lab, &["doctor"]);
    assert!(value["links"].is_array(), "fixture: doctor: {text}");
    value
}

fn seats(doctor: &Value) -> (String, String) {
    let link = doctor["links"].as_array().unwrap().iter().find(|link| link["link"] == "seats").unwrap();
    (link["status"].as_str().unwrap().into(), link["message"].as_str().unwrap().into())
}

/// The seat's own command as doctor's next step.
fn next(lab: &Lab, command: &str) -> Value {
    json!(["team-agent", command, SEAT, "--workspace", lab.cwd.path, "--team", TEAM, "--json"])
}

fn state_file(lab: &Lab) -> std::path::PathBuf {
    lab.root.join(".team/runtime/state.json")
}

/// The same seat after an ordinary, finished stop.
fn settle(lab: &Lab) {
    operation(lab, TransactionKind::Teardown, Outcome::Compensated);
    let mut seat = lab.seat().unwrap();
    seat.status = SeatStatus::Stopped;
    store(lab).fixture_put_seat(&seat).unwrap();
    edit_rows(lab, |row| {
        row["status"] = json!("stopped");
        row["explicit_stop"] = json!(true);
    });
}

#[test]
fn r_a_seat_that_exits_after_its_stop_timed_out_reads_like_any_stopped_seat() {
    for (label, outcome, exit) in [
        ("late-gone", Outcome::NeedsRecovery, exit_with_pane as fn(&Lab)),
        ("late-dead", Outcome::NeedsRecovery, exit_leaving_pane),
        ("late-cut", Outcome::Running, exit_with_pane),
    ] {
        let lab = lab(label);
        operation(&lab, TransactionKind::Teardown, outcome);
        exit(&lab);
        let late = node(&lab);
        assert_eq!((&late["runtime_status"], &late["observation_reason"]), (&json!("stopped"), &Value::Null), "{label}: {late}");
        settle(&lab);
        assert_eq!(late, node(&lab), "{label}: the same fields as after a finished stop");
    }
}

#[test]
fn r_a_process_number_now_used_by_another_process_counts_as_exited() {
    let lab = lab("reused");
    record_process(&lab, |process| process.birth_identity.push_str("-earlier"));
    assert_eq!(sample_process(&lab.seat().unwrap().physical.unwrap().process), ProcessState::Replaced, "fixture");
    operation(&lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
    let node = node(&lab);
    assert_eq!(node["runtime_status"], "stopped", "{node}");
}

#[test]
fn r_doctor_has_nothing_to_repair_in_a_seat_that_exited_after_its_stop_timed_out() {
    for (label, exit) in [("doctor-gone", exit_with_pane as fn(&Lab)), ("doctor-dead", exit_leaving_pane)] {
        let lab = lab(label);
        operation(&lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
        exit(&lab);
        let late = doctor(&lab);
        let (status, message) = seats(&late);
        assert!(status == "PASS" && !message.contains(SEAT), "{label}: seats {status}: {message}");
        settle(&lab);
        let stopped = doctor(&lab);
        assert_eq!((&late["links"], &late["next_action"]), (&stopped["links"], &stopped["next_action"]), "{label}: as after a finished stop");
    }
}

#[test]
fn r_reading_a_late_exit_as_stopped_settles_nothing() {
    let lab = lab("read-only");
    let stop = operation(&lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
    exit_with_pane(&lab);
    let (seat, state) = (lab.seat(), std::fs::read(state_file(&lab)).unwrap());
    let read = node(&lab);
    doctor(&lab);
    let store = store(&lab);
    assert_eq!((lab.seat(), std::fs::read(state_file(&lab)).unwrap()), (seat, state), "the seat's records");
    assert_eq!(store.operation(&stop.id).unwrap(), stop, "the unfinished stop");
    assert!(store.leased(&SeatId::new(SEAT).unwrap()).unwrap(), "the lease");
    assert_eq!(read["runtime_status"], "stopped", "{read}");
}

#[test]
fn r_doctor_says_a_seat_still_running_after_its_stop_is_not_finished_and_names_stop() {
    for (label, outcome) in [("alive", Outcome::NeedsRecovery), ("alive-cut", Outcome::Running)] {
        let lab = lab(label);
        operation(&lab, TransactionKind::Teardown, outcome);
        let doctor = doctor(&lab);
        assert_eq!(sample_process(&lab.process), ProcessState::Alive, "fixture");
        let want = ("FAIL".to_owned(), format!("{SEAT}: stop not finished; process still running"));
        assert_eq!(seats(&doctor), want, "{label}");
        assert_eq!(doctor["next_action"]["argv"], next(&lab, "stop"), "{label}");
    }
}

#[test]
fn r_doctor_says_when_the_process_of_an_unfinished_stop_cannot_be_checked() {
    let lab = lab("unverified");
    unverifiable(&lab);
    let doctor = doctor(&lab);
    assert_eq!(seats(&doctor), ("FAIL".into(), format!("{SEAT}: stop not finished; process state unverified")));
    assert_eq!(doctor["next_action"]["argv"], next(&lab, "stop"));
}

#[test]
fn r_doctor_gives_the_reason_an_address_could_not_be_found() {
    // An unfinished restart also hides the address, and its pane is still there.
    let lab = lab("lookup");
    operation(&lab, TransactionKind::Restart, Outcome::NeedsRecovery);
    let doctor = doctor(&lab);
    let (status, message) = seats(&doctor);
    assert!(lab.server.panes().contains(&lab.pane), "fixture");
    assert_eq!((status.as_str(), message.as_str()), ("FAIL", "worker: recipient_not_running: native lifecycle not settled"));
    assert_eq!(doctor["next_action"]["argv"], next(&lab, "restart"));
}

/// An unfinished stop whose recorded process exists but may not be inspected.
fn unverifiable(lab: &Lab) {
    record_process(lab, |process| process.pid = 1);
    let state = sample_process(&lab.seat().unwrap().physical.unwrap().process);
    assert!(matches!(state, ProcessState::Unknown(_)), "fixture: {state:?}");
    operation(lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
}

#[test]
fn g_a_seat_running_or_unverified_after_its_stop_stays_unknown() {
    let running = lab("status-alive");
    operation(&running, TransactionKind::Teardown, Outcome::NeedsRecovery);
    let read = node(&running);
    assert_eq!(read["runtime_status"], "unknown", "running: {read}");
    drop(running);
    let unverified = lab("status-unverified");
    unverifiable(&unverified);
    let read = node(&unverified);
    assert_eq!(read["runtime_status"], "unknown", "unverified: {read}");
}

/// Without a stop that is still open, a process that is gone has crashed.
#[test]
fn g_a_crash_is_still_a_missing_pane_to_restart() {
    for (label, refused_stop) in [("crash", false), ("crash-refused", true)] {
        let lab = lab(label);
        if refused_stop {
            // A stop that typed nothing is over; it does not explain a later exit.
            operation(&lab, TransactionKind::Teardown, Outcome::Compensated);
        }
        exit_with_pane(&lab);
        let (read, doctor) = (node(&lab), doctor(&lab));
        assert_eq!((&read["runtime_status"], &read["observation_reason"]), (&json!("unknown"), &json!("pane_missing")), "{label}: {read}");
        assert_eq!(seats(&doctor), ("FAIL".into(), format!("{SEAT}: pane missing")), "{label}");
        assert_eq!(doctor["next_action"]["argv"], next(&lab, "restart"), "{label}");
    }
}

#[test]
fn g_an_unfinished_restart_does_not_make_a_gone_process_a_stopped_seat() {
    let lab = lab("restart-gone");
    operation(&lab, TransactionKind::Restart, Outcome::NeedsRecovery);
    exit_with_pane(&lab);
    let read = node(&lab);
    assert_eq!(read["runtime_status"], "unknown", "{read}");
}

#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "contract TUI input profiles are declared for macOS only")]
fn r_a_seat_that_exited_late_starts_again_by_name() {
    let lab = lab("start-again");
    operation(&lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
    exit_with_pane(&lab);
    // The lab's seat never recorded a session, so there is none to resume.
    let (code, _, text) = ta(&lab, &["start", SEAT, "--session", "fresh"]);
    assert_eq!(code, Some(0), "{text}");
    let seat = lab.seat().expect("the started seat");
    assert_eq!(sample_process(&seat.physical.as_ref().unwrap().process), ProcessState::Alive, "{text}");
    assert_ne!(seat.identity.instance.as_str(), "instance-first", "{text}");
    assert!(store(&lab).unfinished().unwrap().is_empty(), "the timed-out stop is settled: {text}");
}

#[test]
fn g_a_seat_still_running_after_its_stop_is_not_replaced_by_a_start() {
    let lab = lab("start-alive");
    let stop = operation(&lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
    let (code, _, text) = ta(&lab, &["start", SEAT, "--session", "fresh"]);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(sample_process(&lab.process), ProcessState::Alive, "{text}");
    assert_eq!(lab.seat().unwrap(), stop.target, "{text}");
}

#[test]
fn g_stopping_a_seat_that_exited_late_settles_its_stop() {
    let lab = lab("stop-again");
    operation(&lab, TransactionKind::Teardown, Outcome::NeedsRecovery);
    exit_with_pane(&lab);
    let (code, _, text) = ta(&lab, &["stop", SEAT]);
    assert_eq!(code, Some(0), "{text}");
    assert!(store(&lab).unfinished().unwrap().is_empty(), "{text}");
    assert_eq!(node(&lab)["runtime_status"], "stopped", "{text}");
}
