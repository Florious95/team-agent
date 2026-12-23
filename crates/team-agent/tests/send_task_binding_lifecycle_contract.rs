//! Open tasks across the real lifecycle commands of a launched fake team: stop, start and restart keep
//! them; only a reset that discards the session, or a removal, clears them. Written blind from the
//! contract (backend:delivery/a-task-is-open-for-its-recipient-..., continuity reset and remove notes).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "e2e/framework.rs"]
#[allow(dead_code)]
pub mod framework;
#[path = "support/task_report.rs"]
mod task_report;

use framework::*;
use serde_json::{json, Value};

struct Team {
    ws: TestWorkspace,
    key: &'static str,
}

impl Team {
    fn start(key: &'static str) -> Self {
        let ws = TestWorkspace::new(key).with_fake_spec(&["a", "b"]);
        let started = quick_start_fake(&ws, key);
        assert!(
            quick_start_workers_available(&started),
            "FIXTURE: {} {}",
            started.stdout,
            started.stderr
        );
        Self { ws, key }
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let mut argv = args.to_vec();
        argv.extend([
            "--workspace",
            self.ws.path().to_str().unwrap(),
            "--team",
            self.key,
            "--json",
        ]);
        run_ta(&self.ws, &argv)
    }

    fn succeed(&self, args: &[&str]) {
        let result = self.run(args);
        assert!(
            result.is_success(),
            "{args:?}: {} {}",
            result.stdout,
            result.stderr
        );
    }

    fn assign(&self, seat: &str, task: &str) {
        let sent = self.run(&["send", seat, &format!("do {task}"), "--task", task, "--detail"]);
        assert!(sent.is_success(), "{} {}", sent.stdout, sent.stderr);
        assert_eq!(sent.json()["submission"], json!("physical"), "{}", sent.stdout);
    }

    fn open(&self, seat: &str) -> Vec<String> {
        task_report::open_ids(self.ws.path(), self.key, seat)
    }

    fn report(&self, seat: &str, summary: &str) -> task_report::Call {
        let arguments = json!({"status": "success", "summary": summary});
        task_report::call(self.ws.path(), self.key, seat, arguments)
    }

    fn stored(&self, seat: &str) -> Vec<Value> {
        let inbox = team_agent::inbox_store::read(self.ws.path(), seat, 100, Some(self.key)).unwrap();
        inbox["messages"].as_array().cloned().unwrap_or_default()
    }

    fn inbox(&self) -> std::path::PathBuf {
        self.ws.path().join(".team/inbox").join(self.key)
    }
}

impl Drop for Team {
    fn drop(&mut self) {
        task_report::set_mode(&self.inbox(), 0o700);
        let _ = self.run(&["stop"]);
    }
}

#[test]
fn stopping_starting_and_restarting_keep_open_tasks() {
    let team = Team::start("taskkeep");
    team.assign("a", "K");
    team.succeed(&["stop-agent", "a"]);
    assert_eq!(team.open("a"), ["K"], "after stop");
    let missed = team.run(&["send", "a", "do J", "--task", "J", "--detail"]);
    assert_eq!(
        missed.json()["submission"],
        json!("not_attempted"),
        "{}",
        missed.stdout
    );
    assert_eq!(team.open("a"), ["K"], "a stopped seat gets no new open task");

    team.succeed(&["start-agent", "a", "--allow-fresh", "--no-display"]);
    assert_eq!(team.open("a"), ["K"], "after start");
    team.succeed(&["agent", "restart", "a"]);
    assert_eq!(team.open("a"), ["K"], "after a seat restart");
    let restarted = team.run(&["restart", "--allow-fresh"]);
    assert!(
        restart_rebuild_completed(&restarted.json()),
        "{} {}",
        restarted.stdout,
        restarted.stderr
    );
    assert_eq!(team.open("a"), ["K"], "after a team restart");
    team.report("a", "K is done").assert_filed("K");
}

#[test]
fn only_an_explicit_discard_resets_the_tasks_of_that_seat() {
    let team = Team::start("taskreset");
    team.assign("a", "R");
    team.report("a", "R is done").assert_filed("R");
    team.assign("a", "K");
    team.assign("b", "J");
    let refused = team.run(&["reset-agent", "a"]);
    assert_eq!(refused.json()["ok"], json!(false), "{}", refused.stdout);
    assert!(
        refused.stdout.contains("--discard-session"),
        "{}",
        refused.stdout
    );
    assert_eq!(team.open("a"), ["K"], "a refused reset keeps the set");

    let messages = team.stored("a");
    let results = task_report::results(team.ws.path(), team.key);
    team.succeed(&["reset-agent", "a", "--discard-session"]);
    // Neither open (K) nor last reported (R).
    team.report("a", "a fresh start").assert_filed("manual");
    assert_eq!(team.stored("a"), messages, "stored messages stay");
    assert_eq!(
        task_report::results(team.ws.path(), team.key)[..results.len()],
        results[..]
    );
    assert_eq!(team.open("b"), ["J"], "a sibling keeps its own");

    team.assign("a", "K");
    assert_eq!(team.open("a"), ["K"], "the reset seat takes tasks again");
}

#[test]
fn removing_a_seat_clears_its_tasks_and_a_namesake_inherits_none() {
    let team = Team::start("taskremove");
    team.assign("b", "R");
    team.report("b", "R is done").assert_filed("R");
    team.assign("b", "K");
    let refused = team.run(&["remove-agent", "b"]);
    assert_eq!(refused.json()["status"], json!("refused"), "{}", refused.stdout);
    assert_eq!(team.open("b"), ["K"], "a refused removal keeps the set");

    let role = team.ws.path().join("namesake.md");
    std::fs::copy(team.ws.path().join("agents/b.md"), &role).unwrap();
    let messages = team.stored("b");
    team.succeed(&["remove-agent", "b", "--from-spec", "--confirm", "--force"]);
    team.succeed(&[
        "add-agent",
        "b",
        "--role-file",
        role.to_str().unwrap(),
        "--no-display",
    ]);
    team.report("b", "the new b").assert_filed("manual");
    assert_eq!(team.stored("b"), messages, "stored messages stay");
}

/// While the record cannot be removed, a reset or removal either reports failure or has truly cleared
/// it by other means. It never succeeds and leaves the old tasks to the next seat of that name.
#[test]
fn a_record_that_cannot_be_cleared_is_never_silently_inherited() {
    let team = Team::start("taskstuck");
    for (seat, args) in [
        (
            "b",
            &["remove-agent", "b", "--from-spec", "--confirm", "--force"][..],
        ),
        ("a", &["reset-agent", "a", "--discard-session"][..]),
    ] {
        team.assign(seat, "K");
        let result = {
            let _frozen = task_report::ReadOnly::hold(team.inbox());
            team.run(args)
        };
        if result.is_success() {
            assert!(
                team.open(seat).is_empty(),
                "{args:?} left K behind: {}",
                result.stdout
            );
        } else {
            assert_eq!(
                result.json()["ok"],
                json!(false),
                "{} {}",
                result.stdout,
                result.stderr
            );
            if seat == "b" {
                assert_eq!(team.open(seat), ["K"], "a rolled-back removal keeps the set");
            }
        }
    }
}
