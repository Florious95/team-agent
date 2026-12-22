#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! inbox AGENT --after CURSOR --wait SECONDS --json. These cases measure the
//! one-second wake bound, so .config/nextest.toml runs them in the exclusive tier.
#[path = "support/inbox_cursor.rs"]
mod support;
use std::{
    fs,
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};
use support::*;

/// The promised bound, from a finished write to a finished answer.
const WAKE: Duration = Duration::from_secs(1);
/// Long enough for the CLI to start and locate its position.
const SETTLE: Duration = Duration::from_millis(700);

fn waiting(fx: &Fixture, cursor: &str, seconds: &str) -> Running {
    let mut reader = fx.reader("alpha", "leader", &["--after", cursor, "--wait", seconds]);
    sleep(SETTLE);
    reader.assert_waiting();
    reader
}

fn one_record() -> (Fixture, String) {
    let fx = Fixture::alpha();
    fx.raw(1, &frame("one", 1));
    let cursor = fx.after("0").cursor;
    (fx, cursor)
}

#[test]
fn existing_rows_return_at_once() {
    let (fx, one) = one_record();
    fx.raw(1, &frame("two", 2));
    for (start, expected) in [("0", vec!["one", "two"]), (&one[..], vec!["two"])] {
        let begun = Instant::now();
        let page = fx.page(&["--after", start, "--wait", "3600"]);
        assert_eq!(page.texts(), expected);
        assert!(
            begun.elapsed() < Duration::from_secs(3),
            "{:?}",
            begun.elapsed()
        );
    }
}

#[test]
fn a_new_record_wakes_every_kind_of_start_within_a_second() {
    for start in ["cursor", "end"] {
        let (fx, one) = one_record();
        let mut reader = waiting(&fx, if start == "end" { "end" } else { &one }, "30");
        fx.store("two");
        let page = reader.finish(WAKE).page("leader");
        assert_eq!(page.texts(), ["two"], "{start}");
        assert_eq!(fx.after(&one).cursor, page.cursor);
    }
    // An inbox that does not exist yet is awaited, not created.
    for start in ["0", "end"] {
        let fx = Fixture::alpha();
        let before = fx.snapshot();
        let mut reader = waiting(&fx, start, "30");
        assert!(fx.snapshot() == before, "waiting created something");
        fx.store("first");
        let page = reader.finish(WAKE).page("leader");
        assert_eq!(page.texts(), ["first"], "{start}");
    }
}

#[test]
fn a_deadline_without_records_is_an_empty_success() {
    let (fx, one) = one_record();
    let empty = Fixture::alpha();
    for (fx, start, cursor) in [
        (&fx, &one[..], &one[..]),
        (&fx, "end", &one[..]),
        (&empty, "0", "0"),
        (&empty, "end", "0"),
    ] {
        let before = fx.snapshot();
        let begun = Instant::now();
        let page = fx.page(&["--after", start, "--wait", "1"]);
        let took = begun.elapsed();
        page.assert_nothing_new(cursor);
        assert_eq!(page.malformed, 0);
        assert!(
            took >= Duration::from_millis(990) && took < Duration::from_secs(3),
            "{took:?}"
        );
        assert!(fx.snapshot() == before, "waiting wrote something");
    }
}

#[test]
fn only_a_complete_record_for_this_reader_wakes_it() {
    let fx = Fixture::new(&["alpha", "beta"]);
    fx.raw(1, &frame("one", 1));
    let one = fx.after("0").cursor;
    let mut reader = waiting(&fx, &one, "5");
    let mut torn = frame("torn", 3);
    torn.pop();
    let noise: [(&str, &dyn Fn()); 6] = [
        ("another team", &|| drop(fx.store_to("beta", "leader", "b"))),
        ("another recipient", &|| {
            drop(fx.store_to("alpha", "worker", "w"))
        }),
        ("a flat file", &|| {
            fs::write(
                fx.ws().join(".team/inbox/alpha/leader.jsonl"),
                "{\"team\":\"alpha\"}\n",
            )
            .unwrap()
        }),
        ("a damaged line", &|| fx.raw(1, b"broken\n")),
        ("a foreign frame", &|| {
            fx.raw(1, &frame_for("beta", "foreign", 2))
        }),
        ("a torn tail", &|| fx.raw(1, &torn)),
    ];
    for (name, write) in noise {
        write();
        sleep(Duration::from_millis(400));
        println!("after {name}");
        reader.assert_waiting();
    }
    let page = reader.finish(Duration::from_secs(6)).page("leader");
    page.assert_nothing_new(&one);
    assert_eq!(page.malformed, 1, "the damaged line is still reported");
}

#[test]
fn a_torn_record_wakes_the_reader_only_when_its_newline_arrives() {
    let (fx, one) = one_record();
    let mut reader = waiting(&fx, &one, "30");
    let mut torn = frame("two", 2);
    torn.pop();
    fx.raw(1, &torn);
    sleep(SETTLE);
    reader.assert_waiting();
    fx.raw(1, b"\n");
    assert_eq!(reader.finish(WAKE).page("leader").texts(), ["two"]);
}

#[test]
fn a_writer_discarding_its_torn_tail_is_not_a_replaced_log() {
    let (fx, one) = one_record();
    let mut reader = waiting(&fx, &one, "30");
    let mut torn = frame(&"z".repeat(4096), 2);
    torn.pop();
    fx.raw(1, &torn);
    let long = fs::metadata(fx.segment(1)).unwrap().len();
    sleep(SETTLE);
    reader.assert_waiting();
    fx.store("two"); // drops the uncommitted frame, then appends a shorter one
    assert!(fs::metadata(fx.segment(1)).unwrap().len() < long);
    assert_eq!(reader.finish(WAKE).page("leader").texts(), ["two"]);
}

#[test]
fn a_record_in_a_new_segment_wakes_the_reader() {
    let (fx, one) = one_record();
    let mut reader = waiting(&fx, &one, "30");
    fx.raw(2, &frame("two", 2));
    assert_eq!(reader.finish(WAKE).page("leader").texts(), ["two"]);
}

#[test]
fn losing_the_cursor_record_ends_the_wait_within_a_second() {
    let changes: [(&str, &dyn Fn(&Fixture)); 3] = [
        ("deleted", &|fx| {
            fs::remove_dir_all(fx.log("alpha", "leader")).unwrap()
        }),
        ("replaced", &|fx| {
            let next = fx.ws().join("next");
            fs::write(&next, [frame("new", 1), frame("newer", 2)].concat()).unwrap();
            fs::rename(next, fx.segment(1)).unwrap();
        }),
        // Same length, same inode: only checking the record itself can tell.
        ("damaged", &|fx| {
            fs::write(fx.segment(1), corrupt(&frame("one", 1))).unwrap()
        }),
    ];
    for (name, change) in changes {
        let (fx, one) = one_record();
        let mut reader = waiting(&fx, &one, "30");
        change(&fx);
        println!("cursor record {name}");
        reader.finish(WAKE).refused(NOT_FOUND);
    }
}

#[test]
fn a_gap_that_appears_during_the_wait_is_refused() {
    let (fx, one) = one_record();
    let mut reader = waiting(&fx, &one, "30");
    fx.raw(1, &frame("three", 3));
    reader
        .finish(Duration::from_secs(5))
        .refused("seq_gap: expected 2, found 3");
}

#[test]
fn an_interrupted_reader_can_reread_the_same_rows() {
    let (fx, one) = one_record();
    let before = fx.snapshot();
    let mut reader = waiting(&fx, &one, "30");
    assert!(
        fx.snapshot() == before,
        "the waiting reader registered itself"
    );
    let table = Command::new("/bin/ps")
        .args(["-axo", "ppid="])
        .output()
        .unwrap();
    let parent = reader.pid().to_string();
    assert!(
        !String::from_utf8_lossy(&table.stdout)
            .lines()
            .any(|line| line.trim() == parent),
        "the wait started another process"
    );
    reader.kill();
    assert!(
        fx.snapshot() == before,
        "the killed reader left something behind"
    );

    // Woken, but stopped before its caller saved the cursor.
    let mut reader = waiting(&fx, &one, "30");
    fx.store("two");
    let lost = reader.finish(WAKE).page("leader");
    let again = fx.after(&one);
    assert_eq!((again.rows, again.cursor), (lost.rows, lost.cursor));
}

#[test]
fn several_waiting_readers_all_receive_the_record() {
    let (fx, one) = one_record();
    let mut readers: Vec<_> = (0..4)
        .map(|_| fx.reader("alpha", "leader", &["--after", &one, "--wait", "30"]))
        .collect();
    sleep(SETTLE);
    readers.iter_mut().for_each(Running::assert_waiting);
    fx.store("two");
    let deadline = Instant::now() + WAKE;
    for reader in &mut readers {
        let left = deadline.saturating_duration_since(Instant::now());
        assert_eq!(reader.finish(left).page("leader").texts(), ["two"]);
    }
}

#[test]
fn the_team_is_chosen_once_when_the_wait_starts() {
    let fx = Fixture::alpha();
    let mut reader = fx.spawn(&[
        "inbox", "leader", "--after", "end", "--wait", "30", "--json",
    ]);
    sleep(SETTLE);
    reader.assert_waiting();
    fx.teams(&["alpha", "beta"]); // a fresh lookup would now be ambiguous
    fx.store_to("beta", "leader", "b");
    sleep(SETTLE);
    reader.assert_waiting();
    fx.store("a");
    assert_eq!(reader.finish(WAKE).page("leader").texts(), ["a"]);
}
