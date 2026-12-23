//! send --report-status: how the flag is written and refused, and how it restricts the task's result.
//! cli:commands/send-takes-one-addressing-mode-and-answers-with-a-stored-or-live-receipt and
//! cli:agent-tools/a-report-is-filed-under-an-open-task-or-refused-in-the-same-call.
//! Written blind from the contract.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/task_rig.rs"]
mod task_rig;

use serde_json::{json, Value};
use task_rig::{Gate, Rig, SEAT, TEAM};

fn assign(rig: &Rig, task: &str, body: &str, list: &str) {
    rig.send(body, &["--task", task, "--report-status", list], Gate::Pass)
        .assert_submitted();
}

fn with_status(status: &str) -> Value {
    json!({"status": status, "summary": format!("reported as {status}")})
}

fn not_allowed(status: &str, task: &str, allowed: &[&str]) -> String {
    let allowed: Vec<_> = allowed.iter().map(|word| json!(word).to_string()).collect();
    format!(
        "report_result status {} is not allowed for task {}; allowed: {}",
        json!(status),
        json!(task),
        allowed.join(", ")
    )
}

// ── The flag ────────────────────────────────────────────────────────────────

#[test]
fn a_wrong_status_list_is_a_usage_error_that_changes_nothing() {
    let rig = Rig::new("usage");
    let before = rig.durable();
    let invalid = "invalid value for --report-status";
    let socket = rig.socket.clone();
    let named = |extra: &[&str]| {
        let mut args = vec![SEAT, "never sent", "--team", TEAM];
        args.extend(extra);
        args.into_iter().map(str::to_owned).collect::<Vec<_>>()
    };
    let raw = [
        "--socket",
        &socket,
        "--pane",
        "%0",
        "never sent",
        "--task",
        "K",
        "--report-status",
        "done",
    ];
    let mut cases = vec![
        (
            named(&["--report-status", "done"]),
            vec!["--report-status requires --task"],
        ),
        (
            named(&["--task", "K", "--report-status"]),
            vec!["missing value for --report-status"],
        ),
        (
            named(&[
                "--task",
                "K",
                "--report-status",
                "done",
                "--report-status",
                "failed",
            ]),
            vec!["duplicate option: --report-status"],
        ),
        (
            named(&["--task", "K", "--report-status", "done", "--mailbox"]),
            vec!["--report-status conflicts with --mailbox"],
        ),
        (
            raw.map(str::to_owned).to_vec(),
            vec!["--report-status conflicts with --pane"],
        ),
        // Without --task two rules apply, with it three; the contract does not rank them.
        (
            named(&["--report-status", "done", "--bare"]),
            vec![
                "--bare conflicts with --report-status",
                "--report-status requires --task",
            ],
        ),
        (
            named(&["--task", "K", "--report-status", "done", "--bare"]),
            vec![
                "--bare conflicts with --report-status",
                "--bare conflicts with --task",
            ],
        ),
    ];
    cases.push((
        named(&["--task", "K", "--report-status="]),
        vec![invalid, "missing value for --report-status"],
    ));
    for list in [
        " ",
        ",",
        "done,,failed",
        "done,",
        ",done",
        "done, ,failed",
        "done,done",
        "done, done ",
    ] {
        cases.push((
            named(&["--task", "K", &format!("--report-status={list}")]),
            vec![invalid],
        ));
    }
    for (args, messages) in cases {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let sent = rig.send_exact(&args, Gate::Pass);
        assert_eq!(sent.code, 2, "{args:?}: {}", sent.text);
        assert!(
            messages.iter().any(|message| sent.text.contains(message)),
            "{args:?}: {}",
            sent.text
        );
        assert_eq!(rig.durable(), before, "{args:?} stores and records nothing");
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(rig.received("alpha-worker"), "", "nothing was typed");
    rig.report_plain("no task was opened").assert_filed("manual");
}

#[test]
fn the_list_is_trimmed_word_by_word_and_stored_in_the_given_order() {
    let rig = Rig::new("stored");
    assign(&rig, "K", "do K", " needs review , Done,failed ");
    assert_eq!(
        rig.frame(SEAT, "do K")["report_status"],
        json!(["needs review", "Done", "failed"])
    );
    rig.refuse(
        with_status("done"),
        &not_allowed("done", "K", &["needs review", "Done", "failed"]),
    );
    rig.report(with_status("needs review")).assert_filed("K");
}

#[test]
fn send_help_documents_the_flag() {
    let rig = Rig::new("help");
    let help = task_rig::finish(rig.command(&["send", "--help"], Gate::Pass).spawn().unwrap());
    assert_eq!(help.code, 0, "{}", help.text);
    assert!(help.text.contains("--report-status"), "{}", help.text);
}

// ── The result ──────────────────────────────────────────────────────────────

#[test]
fn only_the_listed_words_are_accepted_and_no_alias_counts() {
    let rig = Rig::new("exact");
    assign(&rig, "K", "do K", "done,failed");
    for status in [
        "success",
        "completed",
        "Done",
        "DONE",
        "fail",
        "done,failed",
        "blocked",
    ] {
        rig.refuse(
            with_status(status),
            &not_allowed(status, "K", &["done", "failed"]),
        );
    }
    assert!(rig.results().is_empty());
    let id = rig
        .report(json!({"status": " done\n", "summary": "trimmed only to compare"}))
        .assert_filed("K");
    assert_eq!(
        rig.result(&id)["envelope"]["status"],
        json!(" done\n"),
        "stored as written"
    );
    assert_eq!(rig.results().len(), 1, "the refused attempts left no record");
}

#[test]
fn a_nonterminal_word_on_the_list_settles_the_task_too() {
    let rig = Rig::new("blocked");
    assign(&rig, "K", "do K", "done,blocked");
    rig.report(with_status("blocked")).assert_filed("K");
    assert!(rig.open().is_empty());
}

#[test]
fn a_later_send_keeps_the_list_unless_it_brings_its_own() {
    let rig = Rig::new("latest");
    assign(&rig, "K", "do K", "done");
    rig.assign("K", "a reminder without a list");
    rig.refuse(with_status("success"), &not_allowed("success", "K", &["done"]));
    assign(&rig, "K", "a reminder with a list", "ready");
    rig.assign("K", "another reminder");
    rig.refuse(with_status("done"), &not_allowed("done", "K", &["ready"]));
    rig.report(with_status("ready")).assert_filed("K");
}

#[test]
fn a_list_can_be_added_to_an_open_task() {
    let rig = Rig::new("added");
    rig.assign("K", "do K");
    assign(&rig, "K", "and use this word", "done");
    rig.refuse(with_status("success"), &not_allowed("success", "K", &["done"]));
}

#[test]
fn a_report_ends_the_list() {
    let rig = Rig::new("ended");
    assign(&rig, "K", "do K", "done");
    rig.report(with_status("done")).assert_filed("K");
    rig.report(with_status("whatever")).assert_filed("K");
    rig.assign("K", "do K again");
    assert_eq!(rig.open_ids(), ["K"]);
    rig.report(with_status("anything")).assert_filed("K");
}

#[test]
fn a_list_restricts_only_its_own_task() {
    let rig = Rig::new("own");
    assign(&rig, "K", "do K", "done");
    rig.assign("J", "do J");
    let report = |task: &str, status: &str| json!({"status": status, "summary": "x", "task_id": task});
    rig.refuse(
        report("K", "free form"),
        &not_allowed("free form", "K", &["done"]),
    );
    rig.report(report("J", "free form")).assert_filed("J");
    rig.report(report("K", "done")).assert_filed("K");
}
