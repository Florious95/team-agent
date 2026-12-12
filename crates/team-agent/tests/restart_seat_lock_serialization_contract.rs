//! P0-H4-4 (row R1, card H4#4): a whole-team restart is serialized by each seat's own lock.
//!
//! Contract (L2 `backend:continuity/lifecycle-changes-to-one-teammate-are-serialized-by-that-teammates-own-lock`):
//! - The lock is the file `.team/station-v1/<team>/locks/seat.<agent>.lock` under the
//!   canonical workspace. A second exclusive request for the same seat waits, retrying every
//!   50 ms; after 5 s it writes one `lifecycle.lock_held_long` event naming `operation` and
//!   `agent_id`; after 30 s it fails.
//! - A whole-team restart, legacy or contract, takes each seat's lock (operation `restart`) at
//!   that seat's physical operation: the spawn of its replacement and the retirement of its
//!   old pane. A concurrent restart, stop, reset or start of the same seat therefore waits for
//!   it, and two whole-team restarts fired together are serialized seat by seat and never
//!   leave two live panes for one seat.
//!
//! Deterministic witness: the test holds seat `alpha`'s lock file itself (an exclusive OS file
//! lock, as a concurrent lifecycle operation on alpha would), runs the shipped `restart`, and
//! observes that the restart waits for alpha instead of spawning alpha's replacement under the
//! held lock; after the lock is released the restart completes with one live pane per seat.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::time::{Duration, Instant};

use serde_json::Value;

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::*;

const TEAM: &str = "h4r1";
const HOLD: Duration = Duration::from_secs(8);

fn event_lines(ws: &TestWorkspace) -> Vec<Value> {
    fs::read_to_string(ws.events_jsonl_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn worker_of(event: &Value) -> Option<&str> {
    event.get("agent_id").or_else(|| event.get("worker_id")).and_then(Value::as_str)
}

#[test]
fn whole_team_restart_waits_for_a_seat_lock_held_by_another_operation() {
    let ws = TestWorkspace::new("h4r1").with_fake_spec(&["alpha", "beta"]);
    let ws_str = ws.path().to_str().unwrap().to_string();
    let started = quick_start_fake(&ws, TEAM);
    assert!(
        quick_start_launched(&started),
        "fixture precondition: the fake team must start\nstdout={}\nstderr={}",
        started.stdout,
        started.stderr
    );
    let alpha_before = ws.read_state()["teams"][TEAM]["agents"]["alpha"]["pane_id"].clone();
    let workspace = ws.path().canonicalize().unwrap();
    let locks = workspace.join(".team/station-v1").join(TEAM).join("locks");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&locks).expect("seat lock dir");
    let lock_path = locks.join("seat.alpha.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .expect("open alpha's seat lock");
    lock_file.lock().expect("hold alpha's seat lock exclusively, as a concurrent seat operation would");
    let events_before = event_lines(&ws).len();

    let (out, held_long, spawned_alpha_under_lock, finished_under_lock) = std::thread::scope(|scope| {
        let restart = scope.spawn(|| run_ta(&ws, &["restart", &ws_str, "--team", TEAM, "--json"]));
        let deadline = Instant::now() + HOLD;
        while Instant::now() < deadline && !restart.is_finished() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let finished_under_lock = restart.is_finished();
        let during: Vec<Value> = event_lines(&ws).into_iter().skip(events_before).collect();
        let held_long: Vec<Value> = during
            .iter()
            .filter(|event| {
                event["event"] == "lifecycle.lock_held_long"
                    && worker_of(event) == Some("alpha")
                    && event["operation"] == "restart"
            })
            .cloned()
            .collect();
        let spawned_alpha_under_lock: Vec<Value> = during
            .iter()
            .filter(|event| {
                event["source"] == "restart"
                    && worker_of(event) == Some("alpha")
                    && matches!(event["event"].as_str(), Some("provider.worker.spawn_argv" | "worker.spawn_timing"))
            })
            .cloned()
            .collect();
        lock_file.unlock().expect("release alpha's seat lock");
        (restart.join().expect("restart thread"), held_long, spawned_alpha_under_lock, finished_under_lock)
    });
    let receipt = out.json();

    assert!(
        spawned_alpha_under_lock.is_empty() && !finished_under_lock,
        "R1 contract (a whole-team restart takes each seat's lock at that seat's physical operation, so it waits \
         while another operation holds the seat) violated: with alpha's seat lock held for {HOLD:?}, the restart \
         spawned alpha's replacement / finished without waiting\nalpha restart spawn events under the lock={spawned_alpha_under_lock:?}\n\
         finished_under_lock={finished_under_lock}\nexit={} receipt={receipt}",
        out.exit_code
    );
    assert!(
        !held_long.is_empty(),
        "R1 contract: a restart waiting more than 5 s for alpha's seat lock writes one lifecycle.lock_held_long event \
         with operation `restart` and agent_id `alpha`; none was written while the lock was held"
    );
    assert!(
        restart_rebuild_completed(&receipt),
        "R1 contract: once the lock is released the restart completes\nexit={} receipt={receipt}",
        out.exit_code
    );
    let state = ws.read_state();
    let alpha_after = state["teams"][TEAM]["agents"]["alpha"]["pane_id"].clone();
    assert!(
        alpha_after.is_string() && alpha_after != alpha_before,
        "R1 contract: alpha was restarted onto one new pane after the wait; before={alpha_before} after={alpha_after}"
    );
}
