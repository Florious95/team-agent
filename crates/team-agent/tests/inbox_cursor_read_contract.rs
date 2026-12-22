#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! inbox AGENT --after CURSOR [-n N] --json: positions, paging, isolation,
//! damaged logs and refusals. Waiting is in inbox_cursor_wait_contract.rs.
#[path = "support/inbox_cursor.rs"]
mod support;
use serde_json::{json, Value};
use std::{fs, time::Duration};
use support::*;
use team_agent::{inbox_store as inbox, station::codec};

#[test]
fn cursor_pages_run_oldest_first_and_resume_strictly_after_the_last_row() {
    let fx = Fixture::alpha();
    for text in ["one", "two", "three", "four", "five"] {
        fx.store(text);
    }
    // The default page size stays 3, but counts from the start, not the tail.
    let first = fx.page(&["--after", "0"]);
    assert_eq!(first.texts(), ["one", "two", "three"]);
    let second = fx.page(&["--after", &first.cursor]);
    assert_eq!(second.texts(), ["four", "five"]);
    fx.page(&["--after", &second.cursor])
        .assert_nothing_new(&second.cursor);

    // One at a time gives the same rows and the same cursors.
    let mut cursor = "0".to_string();
    let mut walked = Vec::new();
    for _ in 0..5 {
        let page = fx.page(&["--after", &cursor, "-n", "1"]);
        assert_eq!(page.rows.len(), 1);
        cursor = page.cursor.clone();
        walked.extend(page.rows);
    }
    let all = fx.after("0");
    assert_eq!(walked, all.rows);
    // Every row cursor, not only the top-level one, is a resume position.
    for (index, from) in all.cursors().iter().enumerate() {
        assert_eq!(fx.after(from).rows, all.rows[index + 1..]);
    }
    let mut distinct = all.cursors();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 5);
}

#[test]
fn equals_form_and_the_only_team_need_no_extra_arguments() {
    let fx = Fixture::alpha();
    fx.store("one");
    let page = fx
        .run(&[
            "inbox",
            "leader",
            "--after=0",
            "--limit=1",
            "--wait=3600",
            "--json",
        ])
        .page("leader");
    assert_eq!(page.texts(), ["one"]);
}

#[test]
fn end_locates_the_tail_without_returning_it_and_is_zero_when_empty() {
    let fx = Fixture::alpha();
    let before = fx.snapshot();
    for start in ["0", "end"] {
        fx.after(start).assert_nothing_new("0");
    }
    assert!(
        fx.snapshot() == before,
        "a missing inbox must not be created"
    );

    fx.store("one");
    fx.store("two");
    let tail = fx.after("0").cursor;
    let end = fx.after("end");
    end.assert_nothing_new(&tail);
    fx.store("three");
    assert_eq!(fx.after(&end.cursor).texts(), ["three"]);
}

#[test]
fn rows_match_default_mode_apart_from_the_added_cursor() {
    let fx = Fixture::alpha();
    let mut result = inbox::record(
        "worker",
        "leader",
        "done\u{2028}\n中文",
        Some("alpha"),
        "result",
    );
    result["task_id"] = json!("task-7");
    result["request_id"] = json!("request-7");
    result["provenance"] = json!({"authority": "seat"});
    // Only outer storage keys are removed; payload keys with those names stay.
    result["envelope"] = json!({"summary": "ok", "checksum": "kept", "seq": 9, "cursor": "kept"});
    inbox::store(&fx.ws(), "leader", &result).unwrap();
    fx.store(&format!("api_key={}", "a".repeat(32)));
    let page = fx.after("0");
    assert_eq!(page.without_cursors(), fx.default_rows());
    let row = &page.rows[0];
    assert_eq!(row["message_id"], result["message_id"]);
    assert_eq!(row["content"], result["content"]);
    assert_eq!(row["envelope"], result["envelope"]);
    assert_eq!(
        (&row["kind"], &row["task_id"]),
        (&json!("result"), &json!("task-7"))
    );
}

#[test]
fn cursors_are_stable_and_reveal_no_storage_position() {
    let fx = Fixture::alpha();
    let stored = fx.store("one");
    fx.store("two");
    let done = fx.run(&[
        "inbox", "leader", "--team", "alpha", "--after", "0", "--json",
    ]);
    let output = done.stdout.clone();
    let page = done.page("leader");
    assert_eq!(page.cursors(), fx.after("0").cursors());
    let reference = &stored.reference;
    let hex = page.rows[0]["cursor"]
        .as_str()
        .unwrap()
        .strip_prefix("ic1_")
        .unwrap();
    assert!(!reference.checksum.contains(hex));
    for leaked in [
        &reference.checksum[..],
        &reference.token()[..],
        "ss1:",
        ".jsonl",
        ".team/inbox",
    ] {
        assert!(!output.contains(leaked), "leaked {leaked}: {output}");
    }
    // The storage dedupe key is not a cursor, and a cursor is not a dedupe key.
    fx.refused(&["--after", &reference.token()], INVALID);
    let mut record = inbox::record("worker", "leader", "one", Some("alpha"), "message");
    record["dedupe_key"] = json!(page.cursor);
    assert!(inbox::store(&fx.ws(), "leader", &record).is_err());
}

#[test]
fn cursors_belong_to_one_team_and_one_recipient() {
    let fx = Fixture::new(&["alpha", "beta"]);
    // Byte-identical frames, so only the team and recipient can tell them apart.
    let same = frame("same", 1);
    fx.raw(1, &same);
    fx.raw_to("alpha", "worker", 1, &same);
    fx.raw_to("beta", "leader", 1, &same);
    fx.raw_to("beta", "leader", 1, &frame_for("beta", "own", 2));

    let leader = fx.after("0");
    let worker = fx.page_of("alpha", "worker", &["--after", "0"]);
    let beta = fx.page_of("beta", "leader", &["--after", "0"]);
    assert_eq!(leader.texts(), ["same"]);
    assert_eq!(worker.texts(), ["same"]);
    // The foreign frame is hidden, yet its sequence number keeps 2 contiguous.
    assert_eq!(beta.texts(), ["own"]);
    assert_ne!(leader.cursor, worker.cursor);
    fx.refused_of("alpha", "worker", &["--after", &leader.cursor], NOT_FOUND);
    fx.refused_of("beta", "leader", &["--after", &leader.cursor], NOT_FOUND);
    fx.refused(&["--after", &worker.cursor], NOT_FOUND);
    fx.refused(&["--after", &beta.cursor], NOT_FOUND);
    // Even when it would return at once if accepted, a wait does not soften this.
    fx.refused(&["--after", &beta.cursor, "--wait", "30"], NOT_FOUND);
}

#[test]
fn two_live_teams_require_an_explicit_choice() {
    let fx = Fixture::new(&["alpha", "beta"]);
    fx.store_to("alpha", "leader", "a");
    fx.store_to("beta", "leader", "b");
    let before = fx.snapshot();
    let done = fx.run(&["inbox", "leader", "--after", "0", "--json"]);
    assert_eq!(done.code, 2, "{done:?}");
    let value = done.json();
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("multiple alive teams"),
        "{value}"
    );
    assert!(value.get("messages").is_none());
    assert!(fx.snapshot() == before);
    assert_eq!(fx.after("0").texts(), ["a"]);
    assert_eq!(
        fx.page_of("beta", "leader", &["--after", "0"]).texts(),
        ["b"]
    );
}

#[test]
fn pages_cross_segments_without_loss_or_repeats() {
    let fx = Fixture::alpha();
    fx.raw(1, &[frame("1", 1), frame("2", 2), frame("3", 3)].concat());
    fx.raw(2, &[frame("4", 4), frame("5", 5)].concat());
    fx.raw(10, &frame("6", 6)); // numeric order, not directory order
    let all = fx.after("0");
    assert_eq!(all.texts(), ["1", "2", "3", "4", "5", "6"]);
    for size in ["1", "2", "3", "4", "5"] {
        let mut cursor = "0".to_string();
        let mut rows = Vec::new();
        for _ in 0..7 {
            let page = fx.page(&["--after", &cursor, "-n", size]);
            if page.rows.is_empty() {
                break;
            }
            cursor = page.cursor.clone();
            rows.extend(page.rows);
        }
        assert_eq!(rows, all.rows, "page size {size}");
    }
}

#[test]
fn a_real_writer_rollover_keeps_the_cursor_valid() {
    let fx = Fixture::new(&["alpha", "beta"]);
    fx.store("before");
    let cursor = fx.after("0").cursor;
    // Fill the first segment to just under 8 MiB with rows this team never sees.
    let mut room = 8 * 1024 * 1024 - fs::metadata(fx.segment(1)).unwrap().len() as usize;
    let filler = "x".repeat(32 * 1024);
    let mut bytes = Vec::new();
    let mut seq = 2;
    loop {
        let next = frame_for("beta", &filler, seq);
        if next.len() > room {
            break;
        }
        room -= next.len();
        bytes.extend(next);
        seq += 1;
    }
    fx.raw(1, &bytes);
    let text = "y".repeat(80 * 1024); // larger than the room any filler frame left
    let stored = fx.store(&text);
    assert_eq!((stored.reference.segment, stored.reference.seq), (2, seq));
    assert_eq!(fx.after(&cursor).texts(), [text.as_str()]);
}

#[test]
fn a_tail_without_a_newline_is_invisible_until_it_is_complete() {
    let fx = Fixture::alpha();
    fx.store("one");
    let one = fx.after("0").cursor;
    let mut torn = frame("two", 2);
    assert_eq!(torn.pop(), Some(b'\n'));
    let (head, rest) = torn.split_at(torn.len() / 2);
    for part in [head, rest] {
        fx.raw(1, part);
        let page = fx.after(&one);
        page.assert_nothing_new(&one);
        assert_eq!(page.malformed, 0);
        fx.after("end").assert_nothing_new(&one);
    }
    fx.raw(1, b"\n");
    assert_eq!(fx.after(&one).texts(), ["two"]);
}

#[test]
fn damaged_lines_are_skipped_and_counted_up_to_the_last_returned_row() {
    let fx = Fixture::alpha();
    let duplicate_key =
        String::from_utf8(frame("dup", 2))
            .unwrap()
            .replacen("{\"v\":1,", "{\"v\":1,\"v\":1,", 1);
    fx.raw(1, &frame("one", 1));
    fx.raw(1, b"not a frame\n");
    fx.raw(1, &corrupt(&frame("bad", 2)));
    fx.raw(1, duplicate_key.as_bytes());
    fx.raw(1, &frame("two", 2));
    fx.raw(1, b"{\"v\":1,\n");

    let one = fx.page(&["--after", "0", "-n", "1"]);
    assert_eq!((one.texts(), one.malformed), (vec!["one"], 0));
    let two = fx.page(&["--after", "0", "-n", "2"]);
    assert_eq!((two.texts(), two.malformed), (vec!["one", "two"], 3));
    // A short page looks as far as the end of the log.
    let all = fx.page(&["--after", "0", "-n", "3"]);
    assert_eq!((all.texts(), all.malformed), (vec!["one", "two"], 4));
    // The trailing bad line never advances the cursor, so it is counted again.
    for _ in 0..2 {
        let page = fx.after(&two.cursor);
        page.assert_nothing_new(&two.cursor);
        assert_eq!(page.malformed, 1);
    }
    fx.after("end").assert_nothing_new(&two.cursor);
}

#[test]
fn a_gap_returns_the_rows_before_it_then_refuses() {
    let fx = Fixture::alpha();
    fx.raw(1, &[frame("1", 1), frame("2", 2), frame("4", 4)].concat());
    let page = fx.after("0");
    assert_eq!(page.texts(), ["1", "2"]);
    let gap = "seq_gap: expected 3, found 4";
    fx.refused(&["--after", &page.cursor], gap);
    fx.refused(&["--after", &page.cursor, "--wait", "30"], gap);
    // A position beyond the gap has nothing missing after it.
    let end = fx.after("end");
    assert!(end.rows.is_empty() && end.cursor != page.cursor);
    fx.raw(1, &frame("5", 5));
    assert_eq!(fx.after(&end.cursor).texts(), ["5"]);
}

#[test]
fn a_log_that_does_not_start_at_one_is_a_gap() {
    let fx = Fixture::alpha();
    fx.raw(1, &frame("2", 2));
    fx.refused(&["--after", "0"], "seq_gap: expected 1, found 2");
}

#[test]
fn another_teams_frame_takes_part_in_the_sequence_check() {
    let fx = Fixture::new(&["alpha", "beta"]);
    fx.raw(1, &[frame("1", 1), frame_for("beta", "hidden", 3)].concat());
    let page = fx.after("0");
    assert_eq!(page.texts(), ["1"]);
    fx.refused(&["--after", &page.cursor], "seq_gap: expected 2, found 3");
}

#[test]
fn an_opaque_record_is_returned_and_restarts_the_sequence_check() {
    let fx = Fixture::alpha();
    fx.raw(1, &frame("1", 1));
    fx.raw(
        1,
        b"{\"v\":2,\"kind\":\"future\",\"seq\":42,\"data\":{\"state\":\"new\"}}\n",
    );
    fx.raw(1, &frame("7", 7));
    let page = fx.after("0");
    assert_eq!(page.texts(), ["1", "<opaque>", "7"]);
    assert_eq!(page.without_cursors(), fx.default_rows());
    assert_eq!(fx.after(&page.cursors()[1]).texts(), ["7"]);
}

#[test]
fn flat_legacy_files_are_neither_read_nor_counted() {
    let fx = Fixture::alpha();
    let row = json!({"message_id": "flat", "created_at": "2026-12-22T00:00:00+00:00", "sender": "worker",
        "recipient": "leader", "team": "alpha", "content": "flat"});
    inbox::append(&fx.ws(), "leader", &row).unwrap();
    fs::write(
        fx.ws().join(".team/inbox/leader.jsonl"),
        "{\"content\":\"global\"}\nbroken\n",
    )
    .unwrap();
    assert!(
        !fx.default_rows().is_empty(),
        "control: default mode merges them"
    );
    for start in ["0", "end"] {
        let page = fx.after(start);
        page.assert_nothing_new("0");
        assert_eq!(page.malformed, 0);
    }
    fx.store("segment");
    assert_eq!(fx.after("0").texts(), ["segment"]);
}

#[test]
fn a_cursor_whose_record_is_gone_is_refused_not_moved() {
    let fx = Fixture::alpha();
    fx.refused(&["--after", UNKNOWN], NOT_FOUND); // missing inbox is not "empty"
    fx.refused(&["--after", UNKNOWN, "--wait", "20"], NOT_FOUND);
    fx.raw(1, &[frame("one", 1), frame("two", 2)].concat());
    let cursors = fx.after("0").cursors();
    fx.refused(&["--after", UNKNOWN], NOT_FOUND);

    // Damaged in place: only the cursor naming that frame is lost.
    fx.raw(2, &frame("three", 3));
    let bytes = [frame("one", 1), corrupt(&frame("two", 2))].concat();
    fs::write(fx.segment(1), bytes).unwrap();
    fx.refused(&["--after", &cursors[1]], NOT_FOUND);

    // Deleted, then rebuilt with a different record at the same sequence.
    fs::remove_dir_all(fx.log("alpha", "leader")).unwrap();
    fx.refused(&["--after", &cursors[0]], NOT_FOUND);
    fx.store("new");
    fx.refused(&["--after", &cursors[0]], NOT_FOUND);
    assert_eq!(fx.after("0").texts(), ["new"]);
}

#[test]
fn a_damaged_tail_whose_sequence_is_reused_refuses_its_old_reader() {
    let fx = Fixture::alpha();
    fx.raw(1, &[frame("one", 1), frame("old", 2)].concat());
    let cursors = fx.after("0").cursors();
    let bytes = [frame("one", 1), corrupt(&frame("old", 2))].concat();
    fs::write(fx.segment(1), bytes).unwrap();
    assert_eq!(fx.store("new").reference.seq, 2);
    fx.refused(&["--after", &cursors[1]], NOT_FOUND);
    let page = fx.after(&cursors[0]);
    assert_eq!((page.texts(), page.malformed), (vec!["new"], 1));
}

#[test]
fn reads_consume_nothing_and_write_nothing() {
    let fx = Fixture::alpha();
    for text in ["one", "two", "three"] {
        fx.store(text);
    }
    fx.raw(1, b"broken\n");
    let before = fx.snapshot();
    let all = fx.after("0");
    for start in ["0", "end", &all.cursors()[0][..], &all.cursor[..]] {
        let first = fx.page(&["--after", start]);
        let again = fx.page(&["--after", start]);
        assert_eq!((first.rows, first.cursor), (again.rows, again.cursor));
    }
    assert!(fx.snapshot() == before, "cursor reads changed the tree");
}

#[test]
fn concurrent_followers_each_receive_every_record_once_in_order() {
    let fx = Fixture::alpha();
    let expected: Vec<String> = (0..20).map(|n| format!("n{n}")).collect();
    std::thread::scope(|scope| {
        let followers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut cursor = "0".to_string();
                    let mut seen = Vec::new();
                    while seen.len() < 20 {
                        let page = fx.page(&["--after", &cursor, "-n", "3", "--wait", "20"]);
                        assert!(!page.rows.is_empty(), "stalled after {seen:?}");
                        seen.extend(page.texts().iter().map(|text| text.to_string()));
                        cursor = page.cursor;
                    }
                    seen
                })
            })
            .collect();
        for text in &expected {
            fx.store(text);
            std::thread::sleep(Duration::from_millis(15));
        }
        for follower in followers {
            assert_eq!(follower.join().unwrap(), expected);
        }
    });
}

#[test]
fn malformed_arguments_are_refused_exactly_and_change_nothing() {
    let fx = Fixture::alpha();
    fx.store("one");
    fx.refused(&["--wait", "5"], "--wait requires --after");
    for value in ["0", "3601", "1.5", "abc", "-1", "1e2", ""] {
        fx.refused(
            &["--after", "0", &format!("--wait={value}")],
            "invalid value for --wait",
        );
    }
    for flag in ["-n", "--limit"] {
        fx.refused(&["--after", "0", flag, "0"], "invalid value for --limit");
        fx.refused(&["--after", "0", flag, "x"], "invalid value for --limit");
    }
    fx.refused(
        &["--after", "0", "--after", "end"],
        "duplicate option: --after",
    );
    fx.refused(&["--after"], "missing value for --after");
    fx.refused(&["--after", "0", "--wait"], "missing value for --wait");
    fx.refused(
        &["--after", "0", "--since", "1"],
        "unknown option for inbox: --since",
    );
    // Both ends of the accepted range.
    for value in ["1", "3600"] {
        assert_eq!(fx.page(&["--after", "0", "--wait", value]).texts(), ["one"]);
    }
}

#[test]
fn after_without_json_is_refused_on_stderr() {
    let fx = Fixture::alpha();
    fx.store("one");
    let before = fx.snapshot();
    let done = fx.run(&["inbox", "leader", "--team", "alpha", "--after", "0"]);
    assert_eq!((done.code, done.stdout.as_str()), (2, ""), "{done:?}");
    assert!(done.stderr.contains("--after requires --json"), "{done:?}");
    assert!(fx.snapshot() == before);
}

#[test]
fn values_that_are_not_cursors_are_refused_without_echo() {
    let fx = Fixture::alpha();
    let token = fx.store("one").reference.token();
    let issued = fx.after("0").cursor;
    let before = fx.snapshot();
    let mut values = vec![
        token,
        issued.to_uppercase(),
        issued.replacen("ic1_", "IC1_", 1),
        issued.replacen("ic1_", "ic2_", 1),
        issued[..issued.len() - 1].to_string(),
        format!("{issued}0"),
        format!("{issued}\n"),
        format!(" {issued}"),
        issued[4..].to_string(),
        format!("ic1_{}", "g".repeat(32)),
        format!("ic1_{}", "A".repeat(32)),
    ];
    values.extend(["", " ", "1", "00", "-1", "END", "latest", "ic1_", "m-one"].map(String::from));
    for value in &values {
        let arg = format!("--after={value}");
        let done = fx
            .reader("alpha", "leader", &[&arg])
            .finish(Duration::from_secs(30));
        done.refused(INVALID);
        if value.trim().len() > 5 {
            assert!(!done.stdout.contains(value.trim()), "echoed {value:?}");
        }
    }
    fx.refused(&["--after", ""], INVALID);
    let done = fx
        .reader("alpha", "leader", &["--after", UNKNOWN])
        .finish(Duration::from_secs(30));
    done.refused(NOT_FOUND);
    assert!(!done.stdout.contains(UNKNOWN));
    assert!(fx.snapshot() == before);
}

#[test]
fn default_mode_output_keeps_its_exact_bytes() {
    let fx = Fixture::alpha();
    fx.raw(
        1,
        &[frame("a", 1), b"broken\n".to_vec(), frame("b", 2)].concat(),
    );
    let row = |text: &str| {
        format!(
            "{{\"content\":\"{text}\",\"created_at\":\"2026-12-22T00:00:00+00:00\",\"kind\":\"message\",\"message_id\":\"m-{text}\",\"recipient\":\"leader\",\"sender\":\"worker\",\"team\":\"alpha\"}}"
        )
    };
    let line = |text: &str| {
        format!("[m-{text}] [worker -> leader] [-] [2026-12-22T00:00:00+00:00] [{text}]\n")
    };
    let cases: [(&[&str], String); 4] = [
        (
            &["--json"],
            format!(
                "{{\"malformed_records\":1,\"messages\":[{},{}],\"recipient\":\"leader\"}}\n",
                row("a"),
                row("b")
            ),
        ),
        (
            &["-n", "1", "--json"],
            format!("{{\"messages\":[{}],\"recipient\":\"leader\"}}\n", row("b")),
        ),
        (
            &["-n", "0", "--json"],
            "{\"messages\":[],\"recipient\":\"leader\"}\n".to_string(),
        ),
        (&[], line("a") + &line("b")),
    ];
    for (tail, expected) in cases {
        let mut args = vec!["inbox", "leader", "--team", "alpha"];
        args.extend_from_slice(tail);
        let done = fx.run(&args);
        assert_eq!((done.code, done.stderr.as_str()), (0, ""), "{done:?}");
        assert_eq!(done.stdout, expected, "{tail:?}");
    }
}

#[test]
fn help_explains_the_program_flags_and_keeps_the_no_polling_reminder() {
    let fx = Fixture::alpha();
    let done = fx.run(&["inbox", "--help"]);
    assert_eq!(done.code, 0, "{done:?}");
    for text in ["--after", "--wait"] {
        assert!(done.stdout.contains(text), "{}", done.stdout);
    }
    assert!(
        done.stdout.to_lowercase().contains("not poll"),
        "{}",
        done.stdout
    );
    // Neither an answer nor a refusal carries the reminder.
    fx.store("one");
    for tail in [
        &["--after", "0"][..],
        &["--after", "end", "--wait", "1"],
        &["--after", UNKNOWN],
    ] {
        let done = fx
            .reader("alpha", "leader", tail)
            .finish(Duration::from_secs(30));
        let text = format!("{}{}", done.stdout, done.stderr).to_lowercase();
        assert!(!text.contains("poll"), "{text}");
    }
}

#[test]
fn wait_stays_retired_and_root_help_gains_no_command() {
    let fx = Fixture::alpha();
    let done = fx.run(&["wait", "--task", "task-1", "--json"]);
    assert_eq!(done.code, 1, "{done:?}");
    let error = done.json()["error"].as_str().unwrap().to_owned();
    assert!(
        error.contains("wait --task is retired; use team-agent inbox to read durable messages"),
        "{error}"
    );
    let done = fx.run(&["wait", "--after", "0", "--json"]);
    assert_eq!(done.code, 2, "{done:?}");
    assert_eq!(
        done.json()["error"],
        "usage error: unknown option for wait: --after"
    );

    let rows: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/wp_t7/catalog.json")).unwrap();
    let golden = rows
        .iter()
        .find(|row| row["argv"] == json!(["--help"]))
        .unwrap();
    let done = fx.run(&["--help"]);
    let expected = golden["stdout"].as_str().unwrap();
    assert_eq!(
        done.stdout,
        expected.replace("{VERSION}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn fixture_frames_use_the_production_codec() {
    // Guards the oracle: the fixed frames decode, the damaged ones do not.
    assert!(codec::decode(&frame("x", 1)).is_ok());
    assert!(codec::decode(&corrupt(&frame("x", 1))).is_err());
}
