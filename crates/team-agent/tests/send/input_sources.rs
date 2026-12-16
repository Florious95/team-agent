//! #526: read the payload once, independently of addressing and framing.
//! Reuse the private tmux composer to observe the paste and Enter, not just the receipt.
use super::{Rig, TEAM};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::io::{pipe, PipeReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Output};

const CLI: &str = env!("CARGO_BIN_EXE_team-agent");
const PATH: &str = "message with spaces 文.txt";
const TEXT: &str =
    "  `echo $VAR` 'single quotes' \"double quotes\"\n--stdin --file $HOME 🙂 \u{fffd}  \n\n";
const INVALID_TEXT: &str = "Text must be nonempty UTF-8 without NUL; use clear to remove it";

#[derive(Clone, Copy, Debug)]
enum Source {
    Message,
    File,
    Stdin,
}
use Source::*;

fn team() -> Rig {
    let mut rig = Rig::new("source");
    let worker = rig.spawn("worker", "pi", 0, None);
    let peer = rig.spawn("peer", "pi", 0, None);
    // Only bare input needs a native editor. Framed sends to the fake peer do not schedule rescue.
    rig.write_state(&[(&worker, "pi"), (&peer, "fake")], Value::Null);
    rig
}

fn command(rig: &Rig, args: &[&str]) -> Command {
    let mut cmd = rig.operator_command(CLI, None);
    cmd.args(["send", "--detail", "--team", TEAM, "--json"])
        .args(args);
    cmd
}

// Supply a non-seekable stream and EOF, including for a zero-byte payload.
fn input_pipe(text: &[u8]) -> PipeReader {
    let (reader, mut writer) = pipe().unwrap();
    writer.write_all(text).unwrap();
    reader
}

fn send(rig: &Rig, args: &[&str], source: Source, text: &[u8]) -> Output {
    let mut cmd = command(rig, args);
    match source {
        Message => {
            cmd.arg("--").arg(OsStr::from_bytes(text));
        }
        File => {
            fs::write(rig.root.join(PATH), text).unwrap();
            cmd.args(["--file", PATH]);
        }
        Stdin => {
            cmd.arg("--stdin").stdin(input_pipe(text));
        }
    }
    cmd.output().unwrap()
}

#[track_caller]
fn response(out: Output, code: i32) -> Value {
    assert_eq!(out.status.code(), Some(code), "CLI response: {out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["ok"], code == 0, "{value}");
    value
}

fn check_message(rig: &Rig, seat: &str, receipt: &Value, text: &str) -> Value {
    assert_eq!(receipt["recipient"], seat);
    assert_eq!(receipt["stored"], true);
    assert_eq!(receipt.get("accepted"), Some(&Value::Null));
    let mut messages = rig.inbox(seat);
    assert_eq!(messages.len(), 1, "{messages:?}");
    let record = messages.pop().unwrap();
    assert!(receipt["message_id"].is_string());
    assert_eq!(record["message_id"], receipt["message_id"]);
    assert_eq!(record["content"], text, "inbox must preserve input bytes");
    record
}

fn physical(source: Source, bare: bool) {
    let rig = team();
    let (args, text) = if bare {
        let line = format!("/skill 'quote' $VAR {}  ", "é".repeat(245));
        assert_eq!(line.len(), 512);
        (&["worker", "--bare"][..], line)
    } else {
        (&["peer"][..], TEXT.to_owned())
    };
    let result = response(send(&rig, args, source, text.as_bytes()), 0);
    assert_eq!(result["delivery"], "physical", "{source:?}: {result}");
    assert_eq!(result["status"], "sent");
    assert_eq!(result["live"], true);
    let record = check_message(&rig, args[0], &result, &text);
    let paste = if bare {
        assert_eq!(record["framing"], "bare");
        assert_eq!(result["framing"], "bare");
        assert_eq!(result["session_binding"], "not_reobserved");
        text
    } else {
        format!("Team Agent message from operator:\n\n{text}")
    };
    rig.delivered(args[0], "submitted");
    assert_eq!(rig.pasted(args[0]), paste);
    let enters = rig.enters(args[0]);
    assert_eq!(enters.len(), 1);
    assert_eq!(enters[0]["input"], paste);
}

#[test]
fn positional_delivery_control() {
    physical(Message, false);
    physical(Message, true);
}

#[test]
fn file_preserves_multiline_framed_input() {
    physical(File, false);
}

#[test]
fn stdin_preserves_multiline_framed_input() {
    physical(Stdin, false);
}

#[test]
fn bare_accepts_exactly_512_utf8_bytes_from_file() {
    physical(File, true);
}

#[test]
fn bare_accepts_exactly_512_utf8_bytes_from_stdin() {
    physical(Stdin, true);
}

#[test]
fn mailbox_fanout_preserves_each_source_once_per_recipient_without_typing() {
    for source in [Message, File, Stdin] {
        let rig = team();
        let text = TEXT.replace('\n', "\r\n");
        let args = ["--targets", "worker,peer", "--mailbox"];
        let result = response(send(&rig, &args, source, text.as_bytes()), 0);
        assert_eq!(result["status"], "stored");
        assert_eq!(result["stored"], 2);
        assert_eq!(result["sent"], 0);
        let receipts = result["results"].as_array().unwrap();
        assert_eq!(receipts.len(), 2);
        for seat in ["worker", "peer"] {
            let receipt = receipts.iter().find(|r| r["recipient"] == seat).unwrap();
            assert_eq!(receipt["live"], false);
            check_message(&rig, seat, receipt, &text);
            assert_eq!(rig.count(seat, "paste"), 0);
            assert!(rig.enters(seat).is_empty());
        }
    }
}

#[test]
fn exactly_one_source_is_required_and_double_dash_still_means_literal_text() {
    let rig = team();
    fs::write(rig.root.join(PATH), "file text").unwrap();
    for args in [
        &["worker"][..],
        &["worker", "--file", PATH, "--stdin"],
        &["worker", "--file", PATH, "positional"],
        &["worker", "positional", "--stdin"],
        &["--targets", "worker", "--stdin", "--", "payload"],
    ] {
        let out = command(&rig, args)
            .stdin(input_pipe(b"stdin text"))
            .output()
            .unwrap();
        let err = response(out, 2);
        assert!(
            !err["error"].as_str().unwrap().contains("unknown option"),
            "{args:?}: {err}"
        );
    }
    assert!(rig.inbox("worker").is_empty());
    let out = command(&rig, &["worker", "--mailbox", "--", "--stdin", "--file"])
        .output()
        .unwrap();
    check_message(&rig, "worker", &response(out, 0), "--stdin --file");
}

#[test]
fn reject_invalid_text_with_the_shared_leader_prompt_validation_message() {
    let rig = team();
    fs::write(rig.root.join(PATH), b"").unwrap();
    let reference = rig
        .operator_command(CLI, None)
        .args(["leader-role", "set", "--file", PATH, "--json"])
        .output()
        .unwrap();
    assert_eq!(response(reference, 2)["error"], INVALID_TEXT);
    for source in [File, Stdin] {
        for bytes in [b"".as_slice(), b"before\xffafter", b"before\0after"] {
            let err = response(send(&rig, &["worker", "--mailbox"], source, bytes), 2);
            assert!(
                err["error"].as_str().unwrap().contains(INVALID_TEXT),
                "{source:?}: {err}"
            );
        }
    }
    assert!(rig.inbox("worker").is_empty());
}

#[test]
fn positional_input_cannot_silently_replace_malformed_utf8_or_send_empty_text() {
    let rig = team();
    // Unix argv cannot contain NUL, but it can carry malformed UTF-8.
    for bytes in [b"before\xffafter".as_slice(), b""] {
        let err = response(send(&rig, &["worker", "--mailbox"], Message, bytes), 2);
        assert!(
            err["error"].as_str().unwrap().contains(INVALID_TEXT),
            "{err}"
        );
    }
    assert!(rig.inbox("worker").is_empty());
}

#[test]
fn missing_or_unreadable_file_reports_io_not_text_validation() {
    let rig = team();
    for path in ["missing.txt", "."] {
        let out = command(&rig, &["worker", "--file", path]).output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        let error = body["error"].as_str().unwrap().to_ascii_lowercase();
        assert!(
            !error.contains("unknown option")
                && !error.contains("leader prompt")
                && !error.contains("without nul")
                && ["file", "read", "directory", "i/o"]
                    .iter()
                    .any(|s| error.contains(s)),
            "send should report a file I/O error for {path}: {body}"
        );
    }
    assert!(rig.inbox("worker").is_empty());
}

#[test]
fn bare_applies_positional_refusals_before_any_write_without_trimming() {
    let rig = team();
    let args = ["worker", "--bare"];
    let oversized = format!("{} ", "é".repeat(256));
    for text in [
        "/compact\n",
        "a\nb",
        &oversized,
        "   ",
        "a\tb",
        "/exit",
        " /quit now",
    ] {
        let expected = response(send(&rig, &args, Message, text.as_bytes()), 2);
        assert!(expected["error"].as_str().unwrap().contains("--bare"));
        for source in [File, Stdin] {
            let err = response(send(&rig, &args, source, text.as_bytes()), 2);
            assert_eq!(err["error"], expected["error"], "{source:?}: {text:?}");
        }
    }
    assert!(rig.inbox("worker").is_empty());
    assert_eq!(rig.count("worker", "paste"), 0);
}

#[test]
fn file_and_stdin_do_not_relax_bare_conflicts_or_add_a_raw_alias() {
    let rig = team();
    for source in [File, Stdin] {
        for args in [
            &["worker", "--bare", "--mailbox"][..],
            &["--bare", "--targets", "worker,peer"],
            &[
                "--bare",
                "--socket",
                &rig.socket,
                "--pane",
                "%0",
                "--dialect",
                "pi",
            ],
        ] {
            let err = response(send(&rig, args, source, b"/compact"), 2);
            assert!(err["error"].as_str().unwrap().contains("--bare"), "{err}");
        }
        response(send(&rig, &["worker", "--raw"], source, b"/compact"), 2);
    }
    assert!(rig.inbox("worker").is_empty());
    assert!(rig.inbox("peer").is_empty());
}
