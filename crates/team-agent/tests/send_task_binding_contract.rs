//! backend:delivery/a-task-is-open-for-its-recipient-from-before-submission-until-a-result-is-stored
//!
//! send --task records the task after the message is stored and before anything is submitted, and
//! takes it back only when the submission provably never happened. Written blind from the contract.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/task_rig.rs"]
mod task_rig;

use serde_json::{json, Value};
use std::fs;
use task_rig::task_report::{self, context_path, ReadOnly};
use task_rig::{Gate, Rig, Sent, SEAT, TEAM};

fn pair(id: &str, excerpt: &str) -> (String, String) {
    (id.to_owned(), excerpt.to_owned())
}

fn assert_binding_failed(sent: &Sent) {
    assert_eq!(sent.code, 1, "{}", sent.text);
    assert_eq!(sent.body["ok"], json!(false), "{}", sent.text);
    assert_eq!(sent.body["status"], json!("stored"), "{}", sent.text);
    let error = sent.body["delivery_error"].as_str().unwrap_or_default();
    assert!(error.starts_with("task_binding_failed:"), "{}", sent.text);
}

// ── Recorded before submission ──────────────────────────────────────────────

#[test]
fn a_report_made_before_the_paste_is_acknowledged_already_belongs_to_the_task() {
    let rig = Rig::new("early");
    let (child, _) = rig.send_held("do K now", &["--task", "K"]);
    assert_eq!(rig.frame(SEAT, "do K now")["task_id"], json!("K"), "stored first");
    assert!(
        !rig.received("alpha-worker").contains("do K now"),
        "nothing was submitted yet"
    );
    let id = rig.report_plain("K is done").assert_filed("K");
    assert_eq!(rig.result(&id)["envelope"]["task_id"], json!("K"));

    rig.release(child).assert_submitted();
    rig.wait_received("alpha-worker", "do K now");
    assert!(
        rig.open().is_empty(),
        "the late acknowledgement must not reopen K"
    );
}

#[test]
fn a_report_answers_a_reminder_that_is_still_being_submitted() {
    let rig = Rig::new("reminder");
    rig.assign("K", "do K");
    let (child, _) = rig.send_held("any news on K?", &["--task", "K"]);
    rig.report_plain("K is done").assert_filed("K");
    rig.release(child).assert_submitted();
    assert!(
        rig.open().is_empty(),
        "the report settled both registrations of K"
    );
}

#[test]
fn a_task_whose_sender_was_killed_stays_open() {
    let rig = Rig::new("killed");
    let (child, pid) = rig.send_held("do K", &["--task", "K"]);
    rig.kill_held(child, pid);
    assert_eq!(rig.open(), [pair("K", "do K")]);
    rig.report_plain("late K result").assert_filed("K");
}

// ── Withdrawn only when provably not submitted ──────────────────────────────

#[test]
fn a_send_that_provably_never_reached_the_seat_leaves_no_task() {
    for (case, gate) in [
        ("stopped", Gate::Pass),
        ("dead-pane", Gate::Pass),
        ("before-paste", Gate::FailBefore),
    ] {
        let rig = Rig::new(case);
        match case {
            "stopped" => rig.mutate_seat(SEAT, |seat| seat["status"] = json!("stopped")),
            "dead-pane" => rig.mutate_seat(SEAT, |seat| seat["pane_id"] = json!("%999999")),
            _ => {}
        }
        let sent = rig
            .send("do K", &["--task", "K"], gate)
            .assert_phase("not_attempted");
        assert_eq!(sent.body["status"], json!("stored"), "{case}: {}", sent.text);
        assert_eq!(
            rig.frame(SEAT, "do K")["task_id"],
            json!("K"),
            "{case}: the message is kept"
        );
        // Never open and never reported: exactly as if K had not been sent.
        rig.report_plain("unrelated work").assert_filed("manual");
    }
}

#[test]
fn a_send_of_unknown_effect_keeps_the_task_open_for_a_late_report() {
    let rig = Rig::new("uncertain");
    rig.send("do K", &["--task", "K"], Gate::FailDuring)
        .assert_phase("uncertain");
    assert_eq!(rig.open(), [pair("K", "do K")]);
    rig.report_plain("late K result").assert_filed("K");
}

#[test]
fn a_failed_repeat_takes_back_only_itself_and_its_own_status_list() {
    let rig = Rig::new("repeat-fails");
    rig.send("do K", &["--task", "K", "--report-status", "first"], Gate::Pass)
        .assert_submitted();
    rig.send(
        "hurry up",
        &["--task", "K", "--report-status", "second"],
        Gate::FailBefore,
    )
    .assert_phase("not_attempted");
    assert_eq!(rig.open(), [pair("K", "do K")]);
    rig.refuse(
        json!({"status": "second", "summary": "K"}),
        r#"report_result status "second" is not allowed for task "K"; allowed: "first""#,
    );
    rig.report(json!({"status": "first", "summary": "K"}))
        .assert_filed("K");
}

#[test]
fn a_failed_reopening_leaves_the_task_reported() {
    let rig = Rig::new("reopen-fails");
    rig.assign("K", "do K");
    rig.report_plain("K is done").assert_filed("K");
    rig.send("redo K", &["--task", "K"], Gate::FailBefore)
        .assert_phase("not_attempted");
    assert!(rig.open().is_empty());
    rig.report_plain("a supplement").assert_filed("K");
}

#[test]
fn a_task_that_cannot_be_withdrawn_stays_open_with_a_warning() {
    let rig = Rig::new("frozen");
    rig.send("hello", &[], Gate::Pass).assert_submitted();
    let sent = rig.send("do K", &["--task", "K"], Gate::FailBeforeAndFreeze);
    task_report::set_mode(&rig.team_inbox(), 0o700);
    let sent = sent.assert_phase("not_attempted");
    assert_eq!(rig.open(), [pair("K", "do K")]);
    let warned =
        sent.body.as_object().unwrap().iter().any(|(key, value)| {
            key.contains("warning") && value.as_str().is_some_and(|text| !text.is_empty())
        });
    assert!(
        warned,
        "a failed withdrawal is reported as an observation: {}",
        sent.text
    );
}

// ── A task that cannot be recorded is not submitted ─────────────────────────

#[test]
fn a_task_that_cannot_be_recorded_is_stored_but_not_submitted_and_can_be_retried() {
    let rig = Rig::new("unwritable");
    rig.send("hello", &[], Gate::Pass).assert_submitted();
    let args = [SEAT, "do K", "--team", TEAM, "--task", "K", "--message-id", "k-1"];
    {
        let _frozen = ReadOnly::hold(rig.team_inbox());
        let brief = rig.send_exact(&args, Gate::Pass);
        assert_binding_failed(&brief);
        let full = rig.send("do K", &["--task", "K", "--message-id", "k-1"], Gate::Pass);
        assert_binding_failed(&full);
        assert_eq!(full.body["submission"], json!("not_attempted"), "{}", full.text);
        assert_eq!(full.body["message_id"], json!("k-1"));
    }
    assert_eq!(
        rig.frame(SEAT, "do K")["message_id"],
        json!("k-1"),
        "the message is stored once"
    );
    assert!(!rig.received("alpha-worker").contains("do K"));

    let retry = rig
        .send("do K", &["--task", "K", "--message-id", "k-1"], Gate::Pass)
        .assert_submitted();
    assert_eq!(retry.id(), "k-1");
    rig.wait_received("alpha-worker", "do K");
    rig.frame(SEAT, "do K");
    assert_eq!(rig.open(), [pair("K", "do K")]);
}

#[test]
fn an_unreadable_task_record_is_never_taken_for_an_empty_one() {
    let rig = Rig::new("damaged");
    rig.assign("K", "do K");
    let damaged = b"{\"v\":2,\"open\":[{\"task".as_slice();
    fs::write(rig.context(), damaged).unwrap();

    assert_binding_failed(&rig.send("do J", &["--task", "J"], Gate::Pass));
    assert!(!rig.received("alpha-worker").contains("do J"));
    assert_eq!(
        fs::read(rig.context()).unwrap(),
        damaged,
        "the damaged record is not replaced"
    );

    for arguments in [
        json!({"status": "success", "summary": "which task?"}),
        json!({"status": "success", "summary": "which task?", "task_id": "K"}),
    ] {
        let before = rig.durable();
        let call = rig.report(arguments);
        assert!(call.refused, "never filed as manual: {}", call.body);
        assert_eq!(
            call.body["reason"],
            json!("internal_runtime_error"),
            "{}",
            call.body
        );
        assert!(!call.message().is_empty(), "{}", call.body);
        assert_eq!(rig.durable(), before);
    }

    rig.send("no task here", &[], Gate::Pass).assert_submitted();
    assert_eq!(
        fs::read(rig.context()).unwrap(),
        damaged,
        "a send without --task ignores the record"
    );
}

// ── What does not open a task ───────────────────────────────────────────────

#[test]
fn stored_only_raw_and_bare_sends_open_nothing() {
    let rig = Rig::new("unbound");
    for (body, extra) in [
        ("read later", vec!["--task", "K", "--mailbox"]),
        (
            "casefile only",
            vec!["--task", "K", "--presentation-sink", "casefile", "--message-class", "progress"],
        ),
    ] {
        let sent = rig.send(body, &extra, Gate::Pass);
        assert_eq!(
            (sent.code, &sent.body["status"]),
            (0, &json!("stored")),
            "{}",
            sent.text
        );
        assert_eq!(
            rig.frame(SEAT, body)["task_id"],
            json!("K"),
            "the stored record keeps its task"
        );
    }
    let pane = rig.pane(SEAT);
    rig.send_exact(
        &[
            "--socket",
            &rig.socket,
            "--pane",
            &pane,
            "--task",
            "K",
            "raw text",
        ],
        Gate::Pass,
    );
    let bare = rig.send_exact(
        &[SEAT, "bare text", "--team", TEAM, "--bare", "--task", "K"],
        Gate::Pass,
    );
    assert_eq!(bare.code, 2, "{}", bare.text);
    rig.report_plain("unrelated work").assert_filed("manual");
}

#[test]
fn runtime_hints_never_open_a_task_and_only_label_a_seat_without_any_record() {
    let rig = Rig::new("hints");
    let hint = |last: Value| {
        rig.mutate(|state| {
            let team = &mut state["teams"][TEAM];
            team["tasks"] = json!([{"id": "T-1", "assignee": SEAT, "status": "running"}]);
            team["agents"][SEAT]["current_turn_message_id"] = json!("inbox-1-1-1");
            team["agents"][SEAT]["last_submitted_task"] = last;
        });
    };
    hint(Value::Null);
    rig.report_for("elsewhere", "not refused")
        .assert_filed("elsewhere");
    rig.report_plain("no hint").assert_filed("manual");
    hint(json!("L-1"));
    rig.report_for("elsewhere", "still not refused")
        .assert_filed("elsewhere");
    rig.report_plain("labelled").assert_filed("L-1");

    rig.assign("K", "do K");
    assert_eq!(rig.open_ids(), ["K"], "the hint is not an open task");
    rig.report_plain("K is done").assert_filed("K");
    rig.report_plain("a supplement").assert_filed("K");
}

// ── Repeating, reopening and retrying ───────────────────────────────────────

#[test]
fn repeating_an_open_task_continues_it_and_keeps_its_place() {
    let rig = Rig::new("continue");
    rig.assign("K", "do K");
    rig.assign("J", "do J");
    rig.assign("K", "K is urgent");
    assert_eq!(rig.open(), [pair("K", "do K"), pair("J", "do J")]);
    rig.report_for("K", "K is done").assert_filed("K");
    assert_eq!(
        rig.open(),
        [pair("J", "do J")],
        "one report settles every registration of K"
    );
    rig.assign("K", "K needs a fix");
    assert_eq!(
        rig.open(),
        [pair("J", "do J"), pair("K", "K needs a fix")],
        "a new round opens last"
    );
}

#[test]
fn retrying_the_same_message_submits_and_records_only_what_was_not_submitted() {
    let rig = Rig::new("retry");
    let pane = rig.pane(SEAT);
    rig.mutate_seat(SEAT, |seat| seat["pane_id"] = json!("%999999"));
    let retry = ["--task", "K", "--message-id", "k-1"];
    rig.send("do K", &retry, Gate::Pass).assert_phase("not_attempted");
    rig.mutate_seat(SEAT, |seat| seat["pane_id"] = json!(pane));
    rig.send("do K", &retry, Gate::Pass).assert_submitted();
    assert_eq!(
        rig.open(),
        [pair("K", "do K")],
        "an unsubmitted message is recorded when it is retried"
    );

    rig.report_plain("K is done").assert_filed("K");
    let again = rig.send("do K", &retry, Gate::Pass);
    assert_eq!(again.body["duplicate"], json!(true), "{}", again.text);
    assert_eq!(again.body["status"], json!("stored"), "{}", again.text);
    assert!(
        rig.open().is_empty(),
        "a message that was already submitted does not reopen K"
    );
    assert_eq!(rig.received("alpha-worker").matches("do K").count(), 1);
}

#[test]
fn retrying_a_message_of_uncertain_or_unknown_effect_records_nothing() {
    let rig = Rig::new("retry-unsure");
    let unsure = ["--task", "K", "--message-id", "k-1"];
    rig.send("do K", &unsure, Gate::FailDuring)
        .assert_phase("uncertain");
    rig.report_plain("K is done").assert_filed("K");
    rig.send("do K", &unsure, Gate::Pass).assert_phase("uncertain");
    assert!(rig.open().is_empty(), "K stays reported");

    // A record without submission evidence, as older senders left it.
    let body = "do J";
    let mut record = team_agent::inbox_store::record("operator", SEAT, body, Some(TEAM), "message");
    record["presentation"] = json!({"sink": "leader", "class": "message"});
    record["task_id"] = json!("J");
    record["message_id"] = json!("j-1");
    record["request_id"] = json!("j-1");
    team_agent::inbox_store::store(&rig.root, SEAT, &record).unwrap();
    rig.send(body, &["--task", "J", "--message-id", "j-1"], Gate::Pass)
        .assert_phase("unknown");
    assert!(
        rig.open().is_empty(),
        "an unknown effect is neither submitted nor recorded"
    );
    assert!(!rig.received("alpha-worker").contains(body));
}

#[test]
fn a_message_id_cannot_be_reused_for_another_task_or_status_list() {
    let rig = Rig::new("conflict");
    let send = |task: &str, list: &str| {
        rig.send(
            "do it",
            &["--task", task, "--report-status", list, "--message-id", "m-1"],
            Gate::Pass,
        )
    };
    send("K", "done").assert_submitted();
    for (task, list) in [("J", "done"), ("K", "done,failed")] {
        let sent = send(task, list);
        assert_ne!(sent.code, 0, "{}", sent.text);
        assert!(sent.text.contains("request_id_conflict"), "{}", sent.text);
    }
    assert_eq!(rig.open_ids(), ["K"]);
    assert_eq!(rig.frame(SEAT, "do it")["report_status"], json!(["done"]));
}

// ── One set per seat ────────────────────────────────────────────────────────

#[test]
fn concurrent_sends_of_different_tasks_are_all_open() {
    let rig = Rig::new("concurrent");
    let tasks = ["K", "J", "L", "M"];
    std::thread::scope(|scope| {
        for task in tasks {
            let rig = &rig;
            scope.spawn(move || rig.assign(task, &format!("do {task}")));
        }
    });
    let mut open = rig.open_ids();
    open.sort();
    assert_eq!(open, ["J", "K", "L", "M"]);
}

#[test]
fn every_team_seat_has_its_own_set_and_a_fanout_records_each_recipient() {
    let rig = Rig::with("seats", &[(TEAM, &[SEAT, "peer"]), ("beta", &[SEAT])]);
    let open = |team: &str, seat: &str| task_report::open_ids(&rig.root, team, seat);
    rig.assign("K", "do K");
    assert_eq!(open(TEAM, SEAT), ["K"]);
    assert!(open(TEAM, "peer").is_empty());
    assert!(
        open("beta", SEAT).is_empty(),
        "the same seat name in another team is another seat"
    );

    let fanout = |task: &str| {
        let body = format!("everyone: {task}");
        rig.send_exact(
            &[
                "--targets",
                "worker,peer",
                &body,
                "--team",
                TEAM,
                "--task",
                task,
                "--detail",
            ],
            Gate::Pass,
        )
    };
    let both = fanout("F");
    assert_eq!(both.body["sent"], json!(2), "{}", both.text);
    assert_eq!(open(TEAM, SEAT), ["K", "F"]);
    assert_eq!(open(TEAM, "peer"), ["F"]);
    let peer = json!({"status": "success", "summary": "peer did F"});
    task_report::call(&rig.root, TEAM, "peer", peer).assert_filed("F");
    assert_eq!(
        open(TEAM, SEAT),
        ["K", "F"],
        "a peer's report settles only its own task"
    );

    rig.mutate_seat("peer", |seat| seat["pane_id"] = json!("%999999"));
    fanout("G");
    assert_eq!(open(TEAM, SEAT), ["K", "F", "G"]);
    assert!(
        open(TEAM, "peer").is_empty(),
        "only the failed recipient is taken back"
    );
}

#[test]
fn open_tasks_survive_a_crash_a_new_process_and_a_new_pane() {
    let rig = Rig::new("crash");
    rig.assign("K", "do K");
    rig.mutate_seat(SEAT, |seat| seat["status"] = json!("dead"));
    assert_eq!(rig.open_ids(), ["K"]);
    let (pane, pid) = rig.spawn("alpha-worker-2");
    rig.mutate_seat(SEAT, |seat| {
        *seat = json!({"provider": "fake", "status": "running", "window": SEAT, "pane_id": pane,
            "pane_pid": pid, "session_id": "another-session"});
    });
    assert_eq!(rig.open(), [pair("K", "do K")]);
    rig.assign("J", "do J");
    assert_eq!(rig.open_ids(), ["K", "J"]);
}

// ── The previous single-slot record ─────────────────────────────────────────

fn write_v1(rig: &Rig, task: &str, pid: Value) {
    let directory = team_agent::direct_delivery::directory(&rig.root, Some(TEAM)).unwrap();
    let path = context_path(&rig.root, TEAM, SEAT);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = json!({"v": 1, "task_id": task, "message_id": "inbox-1-1-1",
        "endpoint": directory.endpoint(SEAT).unwrap(), "pid": pid});
    fs::write(path, record.to_string()).unwrap();
}

#[test]
fn a_v1_record_names_the_last_reported_task_but_never_an_open_one() {
    let rig = Rig::new("v1");
    write_v1(&rig, "OLD", Value::Null);
    rig.report_for("elsewhere", "OLD is not open")
        .assert_filed("elsewhere");
    rig.report_plain("a supplement").assert_filed("OLD");
    write_v1(&rig, "OLD", Value::Null);
    rig.assign("K", "do K");
    assert_eq!(rig.open(), [pair("K", "do K")]);
    let upgraded: Value = serde_json::from_slice(&fs::read(rig.context()).unwrap()).unwrap();
    assert_ne!(
        upgraded["v"],
        json!(1),
        "the next registration writes the new format: {upgraded}"
    );

    let rig = Rig::new("v1-other-process");
    write_v1(&rig, "OLD", json!(424_242));
    rig.report_plain("another process").assert_filed("manual");
}

// ── Receipts ────────────────────────────────────────────────────────────────

#[test]
fn a_task_adds_nothing_to_any_receipt() {
    let rig = Rig::new("receipts");
    let keys = |sent: &Sent| {
        let mut keys: Vec<_> = sent.body.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    let brief = |body: &str, extra: &[&str]| {
        let mut args = vec![SEAT, body, "--team", TEAM];
        args.extend(extra);
        rig.send_exact(&args, Gate::Pass)
    };
    let four = ["message_id", "ok", "recipient", "status"];
    assert_eq!(keys(&brief("plain", &[])), four);
    assert_eq!(keys(&brief("task", &["--task", "K"])), four);
    assert_eq!(
        keys(&brief("listed", &["--task", "K", "--report-status", "done"])),
        four
    );
    let plain = rig.send("plain detail", &[], Gate::Pass).assert_submitted();
    let task = rig
        .send("task detail", &["--task", "K"], Gate::Pass)
        .assert_submitted();
    assert_eq!(keys(&task), keys(&plain));

    assert_eq!(rig.frame(SEAT, "listed")["report_status"], json!(["done"]));
    for body in ["plain", "task", "plain detail"] {
        assert!(
            rig.frame(SEAT, body).get("report_status").is_none(),
            "no list, no key: {body}"
        );
    }
    assert!(rig.frame(SEAT, "plain").get("task_id").is_none());
}

#[test]
fn a_send_without_a_task_neither_reads_nor_changes_the_set() {
    let rig = Rig::new("plain");
    rig.send("before any task", &[], Gate::Pass).assert_submitted();
    assert!(!rig.context().exists(), "no record appears without --task");
    rig.assign("K", "do K");
    let before = fs::read(rig.context()).unwrap();
    rig.send("an aside", &[], Gate::Pass).assert_submitted();
    rig.send("an aside that fails", &[], Gate::FailBefore)
        .assert_phase("not_attempted");
    assert_eq!(fs::read(rig.context()).unwrap(), before);
    assert_eq!(rig.open(), [pair("K", "do K")]);
}
