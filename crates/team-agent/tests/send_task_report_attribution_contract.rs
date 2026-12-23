//! cli:agent-tools/a-report-is-filed-under-an-open-task-or-refused-in-the-same-call
//!
//! Every cell of the attribution table, repeated and reopened reports, and what a report does when it
//! is interrupted. Written blind from the contract.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/task_rig.rs"]
mod task_rig;

use serde_json::{json, Value};
use std::fs;
use task_rig::task_report::{parse_open, ReadOnly};
use task_rig::{Gate, Rig};

const AMBIGUOUS: &str = "report_result requires task_id because several tasks are open: ";

fn not_open(id: &str, open: &str) -> String {
    format!(
        "report_result task_id {} is not open; open tasks: {open}",
        json!(id)
    )
}

/// K and J, opened in that order.
fn two_open(tag: &str) -> Rig {
    let rig = Rig::new(tag);
    rig.assign("K", "do K");
    rig.assign("J", "do J");
    rig
}

const K_AND_J: &str = r#""K" ("do K"), "J" ("do J")"#;

// ── One open task ───────────────────────────────────────────────────────────

#[test]
fn with_one_open_task_a_missing_id_means_that_task() {
    let rig = Rig::new("one");
    let with = |extra: Value| {
        let mut arguments = json!({"status": "success", "summary": "done"});
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        arguments
    };
    for (index, extra) in [
        json!({}),
        json!({"task_id": null}),
        json!({"task_id": ""}),
        json!({"task_id": " \n\t"}),
        json!({"envelope": {"task_id": null}}),
        json!({"envelope": {"task_id": "  "}, "task_id": ""}),
    ]
    .into_iter()
    .enumerate()
    {
        let task = format!("K-{index}");
        rig.assign(&task, "do it");
        let id = rig.report(with(extra)).assert_filed(&task);
        assert_eq!(
            rig.result(&id)["envelope"]["task_id"],
            json!(task),
            "the record names it too"
        );
        assert!(rig.open().is_empty());
    }
}

#[test]
fn with_one_open_task_any_other_id_is_refused_and_can_be_corrected_at_once() {
    let rig = Rig::new("mismatch");
    rig.assign("Task-K", "do K\nin detail");
    let open = r#""Task-K" ("do K")"#;
    for id in ["other", "task-k", " Task-K", "Task-K "] {
        rig.refuse(
            json!({"status": "success", "summary": "done", "task_id": id}),
            &not_open(id, open),
        );
        rig.refuse(
            json!({"status": "success", "summary": "done", "envelope": {"task_id": id}}),
            &not_open(id, open),
        );
    }
    for id in [json!(7), json!(true), json!(["Task-K"]), json!({"id": "Task-K"})] {
        for arguments in [
            json!({"status": "success", "summary": "done", "task_id": id}),
            json!({"status": "success", "summary": "done", "envelope": {"task_id": id}}),
        ] {
            let before = rig.durable();
            let call = rig.report(arguments);
            call.assert_refused_shape();
            assert!(
                call.message().starts_with("report_result task_id "),
                "{}",
                call.body
            );
            assert!(
                call.message()
                    .ends_with(&format!(" is not open; open tasks: {open}")),
                "{}",
                call.body
            );
            assert_eq!(rig.durable(), before);
        }
    }
    rig.report_for("Task-K", "done").assert_filed("Task-K");
}

// ── Several open tasks ──────────────────────────────────────────────────────

#[test]
fn with_several_open_tasks_the_id_is_required_and_must_be_one_of_them() {
    let rig = two_open("several");
    rig.refuse(
        json!({"status": "success", "summary": "done"}),
        &format!("{AMBIGUOUS}{K_AND_J}"),
    );
    rig.refuse(
        json!({"status": "success", "summary": "done", "task_id": "L"}),
        &not_open("L", K_AND_J),
    );
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        rig.received("alpha-leader"),
        "",
        "a refusal does not notify the leader"
    );

    rig.report_for("J", "J is done").assert_filed("J");
    rig.report_plain("K is done").assert_filed("K");
    assert_eq!(rig.results().len(), 2);
}

#[test]
fn the_envelope_id_wins_over_the_argument_unless_it_is_blank() {
    let rig = two_open("precedence");
    rig.assign("L", "do L");
    let report = |envelope: Value| {
        json!({"status": "success", "summary": "done", "task_id": "K",
        "envelope": {"task_id": envelope}})
    };
    rig.report(report(json!("J"))).assert_filed("J");
    let id = rig.report(report(json!(" "))).assert_filed("K");
    assert_eq!(rig.result(&id)["envelope"]["task_id"], json!("K"));
    assert_eq!(rig.open_ids(), ["L"]);
}

#[test]
fn a_listed_task_shows_the_first_nonblank_line_of_the_message_that_opened_it() {
    let rig = Rig::new("excerpt");
    let quoted = r#"J", "X" ("x"#;
    let long = "长".repeat(100);
    rig.assign("K", "\n  \nfirst line\nsecond line");
    rig.assign(quoted, r#"say "hi""#);
    rig.assign("L", &format!("{long}\nrest"));
    rig.assign("K", "a reminder does not change it");
    let call = rig.report_plain("done");
    call.assert_refused_shape();
    let list = call.message().strip_prefix(AMBIGUOUS).unwrap();
    assert!(
        list.starts_with(&format!(
            r#""K" ("first line"), {} ({}), "L" ("#,
            json!(quoted),
            json!(r#"say "hi""#)
        )),
        "ids and excerpts are JSON strings: {list}"
    );
    let open = parse_open(list);
    assert_eq!(open.len(), 3, "{open:?}");
    let excerpt = &open[2].1;
    assert!(excerpt.chars().count() <= 80, "at most 80 characters: {excerpt}");
    let kept = excerpt.trim_end_matches(['…', '.']);
    assert!(kept.chars().count() >= 70 && long.starts_with(kept), "{excerpt}");
}

// ── No open task ────────────────────────────────────────────────────────────

#[test]
fn without_any_task_a_missing_id_is_manual_and_a_given_id_is_kept_as_it_is() {
    let rig = Rig::new("never");
    rig.report_plain("free work").assert_filed("manual");
    for id in ["anything", " spaced "] {
        let filed = rig.report_for(id, "free work").assert_filed(id);
        assert_eq!(rig.result(&filed)["envelope"]["task_id"], json!(id));
    }
    rig.report_plain("more free work").assert_filed("manual");
}

#[test]
fn after_a_report_a_missing_id_means_the_last_reported_task() {
    let rig = two_open("last");
    rig.report_for("J", "J is done").assert_filed("J");
    rig.report_for("K", "K is done").assert_filed("K");
    let second = rig
        .report(json!({"status": "failed", "summary": "K is not done after all"}))
        .assert_filed("K");
    assert_eq!(
        rig.result(&second)["envelope"]["status"],
        json!("failed"),
        "both results stay visible"
    );
    assert_eq!(rig.results().len(), 3);

    rig.report_for("J", "one more on J").assert_filed("J");
    rig.report_for("unknown", "something else")
        .assert_filed("unknown");
    assert!(rig.open().is_empty(), "naming a task in a report never opens it");
}

// ── The same report again ───────────────────────────────────────────────────

#[test]
fn repeating_a_filed_report_returns_its_receipt_even_while_other_work_is_open() {
    let rig = two_open("repeat");
    let first = rig.report_for("K", "K-MARK").assert_filed("K");
    rig.wait_received("alpha-leader", "K-MARK");
    let before = rig.durable();
    let again = rig.report_for("K", "K-MARK");
    assert_eq!(again.assert_filed("K"), first);
    assert_eq!(again.body["duplicate"], json!(true), "{}", again.body);
    assert_eq!(rig.durable(), before, "no new record and J is untouched");

    rig.refuse(
        json!({"status": "success", "summary": "K, reworded", "task_id": "K"}),
        &not_open("K", r#""J" ("do J")"#),
    );
    assert_eq!(rig.open_ids(), ["J"]);
    rig.report_plain("J is done").assert_filed("J");
    let last = rig.report_plain("J is done");
    assert_eq!(last.body["duplicate"], json!(true), "{}", last.body);
    last.assert_filed("J");
    assert_eq!(rig.results().len(), 2);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        rig.received("alpha-leader").matches("K-MARK").count(),
        1,
        "the leader is told once"
    );
}

#[test]
fn an_identical_report_after_reopening_is_a_new_result() {
    let rig = Rig::new("reopened");
    let mut ids = Vec::new();
    for round in 1..=3 {
        rig.assign("K", &format!("round {round}"));
        let filed = rig.report_plain("K-MARK");
        ids.push(filed.assert_filed("K"));
        assert_ne!(
            filed.body["duplicate"],
            json!(true),
            "round {round} is new: {}",
            filed.body
        );
        assert!(rig.open().is_empty(), "round {round} is settled");
        assert_eq!(rig.results().len(), round, "round {round} adds a record");
        task_rig::wait_until("the leader is told of every round", || {
            rig.received("alpha-leader").matches("K-MARK").count() == round
        });
        let again = rig.report_plain("K-MARK");
        assert_eq!(again.body["duplicate"], json!(true), "{}", again.body);
        assert_eq!(
            &again.assert_filed("K"),
            ids.last().unwrap(),
            "a retry finds its own round"
        );
    }
    ids.dedup();
    assert_eq!(ids.len(), 3);
}

#[test]
fn reports_outside_any_task_keep_their_deduplication() {
    let rig = Rig::new("free");
    for task in ["X", "manual"] {
        let first = rig.report_for(task, "same words").assert_filed(task);
        let again = rig.report_for(task, "same words");
        assert_eq!(again.body["duplicate"], json!(true), "{}", again.body);
        assert_eq!(again.assert_filed(task), first);
    }
    assert_eq!(rig.results().len(), 2);
}

// ── Settling ────────────────────────────────────────────────────────────────

#[test]
fn any_accepted_status_and_any_presentation_settle_the_task() {
    let rig = Rig::new("settle");
    for status in [
        "success",
        "failed",
        "partial",
        "blocked",
        "in progress",
        "triage/needs-review#β",
    ] {
        rig.assign("K", &format!("again for {status}"));
        rig.report(json!({"status": status, "summary": status}))
            .assert_filed("K");
        assert!(rig.open().is_empty(), "{status} settles");
    }
    for sink in ["casefile", "silent"] {
        rig.assign("K", &format!("again for {sink}"));
        rig.report(json!({"status": "success", "summary": sink,
            "presentation": {"sink": sink, "class": "message"}}))
            .assert_filed("K");
        assert!(rig.open().is_empty(), "a {sink} result settles");
    }
}

#[test]
fn a_report_interrupted_after_storing_is_settled_by_repeating_it() {
    let rig = Rig::new("interrupted");
    rig.assign("K", "do K");
    let open = fs::read(rig.context()).unwrap();
    let first = rig.report_for("K", "K is done").assert_filed("K");
    fs::write(rig.context(), open).unwrap(); // the reporter died between storing and settling
    assert_eq!(rig.open_ids(), ["K"], "an unsettled task is still open");
    let again = rig.report_for("K", "K is done");
    assert_eq!(again.assert_filed("K"), first);
    assert_eq!(again.body["duplicate"], json!(true), "{}", again.body);
    assert_eq!(rig.results().len(), 1);
    assert!(rig.open().is_empty(), "the repeated report settles K");
}

#[test]
fn a_stored_result_is_not_a_failure_when_settling_fails() {
    let rig = Rig::new("unsettled");
    rig.assign("warm-up", "create the leader inbox");
    rig.report_plain("ready").assert_filed("warm-up");
    rig.assign("K", "do K");
    let first = {
        let _frozen = ReadOnly::hold(rig.team_inbox());
        rig.report_for("K", "K is done").assert_filed("K")
    };
    rig.result(&first);
    assert_eq!(rig.report_for("K", "K is done").assert_filed("K"), first);
    assert_eq!(rig.results().len(), 2);
    assert!(rig.open().is_empty());
}

#[test]
fn of_two_different_simultaneous_results_one_settles_and_the_other_is_judged_afterwards() {
    let rig = two_open("race");
    let calls: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = ["K is good", "K is bad"]
            .into_iter()
            .map(|summary| {
                let rig = &rig;
                scope.spawn(move || rig.report_for("K", summary))
            })
            .collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let (refused, filed): (Vec<_>, Vec<_>) = calls.iter().partition(|call| call.refused);
    assert_eq!((refused.len(), filed.len()), (1, 1));
    filed[0].assert_filed("K");
    refused[0].assert_refused(&not_open("K", r#""J" ("do J")"#));
    assert_eq!(rig.results().len(), 1);
    assert_eq!(rig.open_ids(), ["J"]);
}

// ── Order of the checks ─────────────────────────────────────────────────────

#[test]
fn a_report_is_checked_for_its_own_faults_before_its_task() {
    let rig = two_open("order");
    for (arguments, exc_type, message) in [
        (
            json!({"summary": "done", "task_id": "L"}),
            "ValueError",
            "report_result requires non-empty string status and summary; missing or invalid: status",
        ),
        (
            json!({"status": "done", "summary": "x", "envelope": {"status": "failed"}}),
            "ValueError",
            "report_result got conflicting values in envelope and arguments: status",
        ),
        (
            json!({"status": "done", "summary": "x", "risks": "none"}),
            "ValueError",
            "report_result list arguments must be arrays: risks",
        ),
        (
            json!({"status": "done", "summary": "x", "tests": [{"status": "executed"}]}),
            "UnsupportedTestEvidenceSchema",
            "unsupported_test_evidence_schema at tests[0]",
        ),
        (
            json!({"status": "done", "summary": "x", "presentation": {"sink": "nowhere", "class": "message"}}),
            "PresentationError",
            "invalid presentation: ",
        ),
    ] {
        let before = rig.durable();
        let call = rig.report(arguments);
        assert!(call.refused, "{}", call.body);
        assert_eq!(call.body["exc_type"], json!(exc_type), "{}", call.body);
        assert!(call.message().starts_with(message), "{}", call.body);
        assert_eq!(rig.durable(), before);
    }
}

#[test]
fn a_repeat_is_recognized_before_the_id_and_the_id_is_checked_before_the_status() {
    let rig = Rig::new("order-status");
    rig.assign("K", "do K");
    let first = rig.report_for("K", "K is done").assert_filed("K");
    rig.send("do J", &["--task", "J", "--report-status", "done"], Gate::Pass)
        .assert_submitted();
    assert_eq!(rig.report_for("K", "K is done").assert_filed("K"), first);
    rig.refuse(
        json!({"status": "nonsense", "summary": "x", "task_id": "L"}),
        &not_open("L", r#""J" ("do J")"#),
    );
}
