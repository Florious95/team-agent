//! Endpoint routing and the two physical absence cases that must still permit migration.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "fixtures/wp_t5/case.rs"]
mod fixture;

use fixture::{Case, TEAM};
use std::fs;
use std::os::unix::{fs::FileTypeExt, net::UnixListener};

const PANE_FORMAT: &str = "#{pane_id}__TA_FIELD__#{session_name}__TA_FIELD__#{window_index}__TA_FIELD__#{window_name}__TA_FIELD__#{pane_index}__TA_FIELD__#{pane_tty}__TA_FIELD__#{pane_current_command}__TA_FIELD__#{pane_active}__TA_FIELD__#{pane_current_path}__TA_FIELD__#{session_attached}__TA_FIELD__#{pane_in_mode}__TA_FIELD__#{pane_pid}__TA_FIELD__#{@team_agent_pane_binding_nonce}";

#[derive(PartialEq)]
enum Receiver {
    Live,
    WrongPane,
    Missing,
    NoClient,
}

fn doctor(receiver: Receiver) {
    let mut case = Case::new();
    if matches!(receiver, Receiver::Live | Receiver::WrongPane) {
        case.live_old();
    }
    if receiver == Receiver::WrongPane {
        // The receiver's server is alive but no longer has the recorded pane number.
        case.tmux(&case.old, &["new-window", "-d", "exec sleep 60"]);
        case.tmux(&case.old, &["kill-pane", "-t", &case.pane]);
    }
    case.seed(&case.old);
    let live = receiver == Receiver::Live;
    for json in [true, false] {
        let mut args = vec!["doctor", "--gate", "comms"];
        if json {
            args.push("--json");
        }
        let output = case.cli(&args, None, receiver == Receiver::NoClient);
        assert_eq!(
            output.status.code(),
            Some(if live { 0 } else { 1 }),
            "doctor exit: {output:?}"
        );
        assert!(output.stderr.is_empty(), "doctor stderr: {output:?}");
        let trace = case.trace();
        let addr = case.old.to_str().unwrap();
        let commands: Vec<_> = trace
            .lines()
            .filter(|line| line.split('\t').any(|s| s == addr))
            .collect();
        if receiver == Receiver::NoClient {
            assert!(commands.is_empty());
        } else {
            assert_eq!(
                commands,
                [format!(
                    "forward\t-S\t{addr}\tlist-panes\t-a\t-F\t{PANE_FORMAT}"
                )]
            );
        }
        let mut text = String::from_utf8(output.stdout).unwrap();
        if json {
            text = text
                .replace(case.ws.to_str().unwrap(), "<WORK>")
                .replace(addr, "<RECEIVER>");
        }
        let expected = match (json, live) {
            (true, true) => include_str!("fixtures/wp_t5/live.json"),
            (true, false) => include_str!("fixtures/wp_t5/stale.json"),
            (false, true) => include_str!("fixtures/wp_t5/live.txt"),
            (false, false) => include_str!("fixtures/wp_t5/stale.txt"),
        };
        assert_eq!(text, expected, "doctor receipt bytes");
    }
}
#[test]
fn doctor_live_receiver() {
    doctor(Receiver::Live);
}
#[test]
fn doctor_stale_receiver() {
    doctor(Receiver::WrongPane);
}
#[test]
fn doctor_absent_receiver() {
    doctor(Receiver::Missing);
}
#[test]
fn doctor_tmux_spawn_error() {
    doctor(Receiver::NoClient);
}

fn converge(stale_inode: bool) {
    let case = Case::new();
    if stale_inode {
        drop(UnixListener::bind(&case.old).unwrap());
        assert!(
            fs::symlink_metadata(&case.old)
                .unwrap()
                .file_type()
                .is_socket(),
            "stale socket inode must still exist without listener"
        );
    } else {
        assert_eq!(
            fs::symlink_metadata(&case.old).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
    case.seed(&case.candidate);
    let receipt = case.claim(None);
    case.check_candidate_forwarded();
    assert_eq!(receipt["status"], "converged");
    let state = case.state();
    for row in [&state, &state["teams"][TEAM]] {
        let marker = &row["topology_convergence"];
        assert_eq!(marker["status"], "converged");
        assert_eq!(marker["reason"], "old_endpoint_dead");
        assert_eq!(marker["old_tmux_endpoint"], case.old.to_str().unwrap());
        for v in [
            &row["tmux_endpoint"],
            &row["tmux_socket"],
            &marker["new_tmux_endpoint"],
        ] {
            assert_eq!(v, case.candidate.to_str().unwrap());
        }
        let worker = row["agents"]["worker"]
            .as_object()
            .expect("convergence must preserve the worker");
        assert!(
            !worker.contains_key("pane_id"),
            "convergence must clear cached worker pane"
        );
    }
}
#[test]
fn missing_old_socket_converges() {
    converge(false);
}
#[test]
fn stale_old_socket_converges() {
    converge(true);
}

#[test]
fn old_server_holds_team() {
    let mut case = Case::new();
    case.live_old();
    case.seed(&case.candidate);
    let receipt = case.claim(None);
    assert_eq!(receipt["status"], "not_converged_old_endpoint_live");
    assert_eq!(receipt["reason"], "old_team_session_live");
    assert_eq!(receipt["persisted"], false);
    let state = case.state();
    case.check_kept(&state);
    case.check_kept(&state["teams"][TEAM]);
}

#[test]
fn failed_candidate_probe_is_unknown() {
    let case = Case::new();
    case.seed(&case.candidate);
    let receipt = case.claim(Some(&case.candidate));
    assert!(
        !case.probe_argv(&case.candidate, "denied").is_empty(),
        "candidate failure must be injected"
    );
    assert_eq!(receipt["status"], "unknown");
    assert_eq!(receipt["persisted"], false);
    let state = case.state();
    case.check_kept(&state);
    case.check_kept(&state["teams"][TEAM]);
}
