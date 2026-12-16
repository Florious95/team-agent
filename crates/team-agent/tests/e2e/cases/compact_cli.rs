//! Verify public projections against actual CLI processes and isolated tmux seats.
use crate::framework::*;
use serde_json::{json, Value};

fn start(id: &str) -> (TestWorkspace, Value) {
    let ws = TestWorkspace::new(id).with_fake_spec(&["worker"]);
    let result = run_ta(
        &ws,
        &[
            "start",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--json",
        ],
    );
    assert!(result.is_success(), "{}, {}", result.stdout, result.stderr);
    let receipt = result.json();
    (ws, receipt)
}

#[test]
fn send_and_mailbox_are_four_keys_with_durable_ids() {
    let (ws, _) = start("briefsend");
    for (flag, status) in [("--mailbox", "stored"), ("", "sent")] {
        let mut args = vec!["send", "worker", status, "--json"];
        if !flag.is_empty() {
            args.push(flag);
        }
        let result = run_ta(&ws, &args);
        assert!(result.is_success(), "{}", result.stderr);
        let doc = result.json();
        assert_receipt_names_inbox_record(&ws, &doc);
        assert_eq!(
            doc,
            json!({"ok":true, "status":status, "message_id":doc["message_id"], "recipient":"worker"})
        );
    }
}

#[test]
fn human_send_is_one_line_and_does_not_claim_acceptance() {
    let (ws, _) = start("briefhuman");
    let result = run_ta(&ws, &["send", "worker", "first"]);
    assert!(result.is_success(), "{}", result.stderr);
    let inbox = team_agent::inbox_store::read(ws.path(), "worker", 1, None).unwrap();
    let line = &result.stdout;
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(
        line.contains("worker")
            && line.contains(inbox["messages"][0]["message_id"].as_str().unwrap())
    );
    assert!(line.to_lowercase().contains("sent"), "{line}");
    assert!(
        !line.contains("physical") && !line.contains("accepted"),
        "{line}"
    );
}

#[test]
fn explicit_detail_preserves_dedupe_without_resubmission() {
    let (ws, _) = start("briefdetail");
    let result = run_ta(
        &ws,
        &["send", "--detail", "worker", "unique-probe", "--json"],
    );
    assert!(result.is_success(), "{} {}", result.stdout, result.stderr);
    let doc = result.json();
    assert_physical_input(&ws, &doc, "unique-probe");
    assert!(doc["record_ref"].is_object());
    assert_eq!(doc["duplicate"], false);
    let key = doc["dedupe_key"].as_str().unwrap();
    let retry = run_ta(
        &ws,
        &[
            "send",
            "worker",
            "unique-probe",
            "--message-id",
            key,
            "--json",
        ],
    );
    assert!(retry.is_success(), "{}", retry.stderr);
    let duplicate = retry.json();
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(duplicate["message_id"], doc["message_id"]);
    assert_eq!(duplicate["status"], "stored");
    let inbox = team_agent::inbox_store::read(ws.path(), "worker", 10, None).unwrap();
    assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn start_and_stop_report_steps_once() {
    let (ws, started) = start("briefsteps");
    let stop = run_ta(&ws, &["stop", "--json"]);
    assert!(stop.is_success(), "{} {}", stop.stdout, stop.stderr);
    let stopped = stop.json();
    for doc in [&started, &stopped] {
        assert_eq!(doc["ok"], true);
        let steps = doc["steps"].as_array().unwrap();
        assert!(!steps.is_empty());
        for step in steps {
            assert_eq!(step["ok"], true);
            assert!(step.get("receipt").is_none(), "nested receipt: {step}");
            assert!(step["action"].is_string() && step["mode"].is_string());
            assert!(step.get("send_commands").is_none());
        }
        for key in [
            "configuration_note",
            "send_commands",
            "current_state",
            "recovery",
        ] {
            assert!(doc.get(key).is_none(), "{key}: {doc}");
        }
        for key in ["skipped", "effects"] {
            if let Some(value) = doc.get(key) {
                assert!(!value.as_array().unwrap().is_empty(), "{key}: {doc}");
            }
        }
    }
    assert_eq!(
        started["task_note"],
        "No task sent. Use team-agent send AGENT MESSAGE."
    );
    assert!(stopped.get("task_note").is_none());
    assert_eq!(stopped["steps"][0]["status"], "ok");
}

#[test]
fn help_explains_search_and_on_demand_evidence() {
    let ws = TestWorkspace::new("briefhelp");
    for (name, required) in [
        ("models", ["--search", "10"]),
        ("send", ["--detail", "--mailbox"]),
        ("status", ["--detail", "contract_seats"]),
    ] {
        let out = run_ta(&ws, &[name, "--help"]);
        assert!(
            out.is_success() && required.iter().all(|word| out.stdout.contains(word)),
            "{name}"
        );
    }
}

#[test]
fn one_shot_guidance_stays_in_help() {
    let ws = TestWorkspace::new("briefpush");
    for command in ["inbox", "doctor", "status"] {
        let out = run_ta(&ws, &[command, "--help"]);
        assert!(
            out.is_success() && out.stdout.to_lowercase().contains("not poll"),
            "{command}"
        );
    }
}

#[test]
fn diagnostics_stay_on_demand_in_success_and_refusal() {
    let (ws, _) = start("briefstatus");
    for args in [
        &["status"][..],
        &["team", "status"],
        &["inbox", "worker"],
        &["doctor"],
    ] {
        for flags in [
            &[][..],
            &["--json"],
            &["--invalid-option"],
            &["--invalid-option", "--json"],
        ] {
            let command = [args, flags].concat();
            let result = run_ta(&ws, &command);
            if flags.contains(&"--invalid-option") {
                assert_eq!(
                    result.exit_code,
                    if args[0] == "team" { 1 } else { 2 },
                    "{command:?}"
                );
            } else if args[0] != "doctor" {
                assert!(result.is_success(), "{command:?}: {}", result.stderr);
            }
            if flags.contains(&"--json") {
                assert!(
                    result.json().get("polling_advisory").is_none(),
                    "{command:?}"
                );
            }
            let both = format!("{}{}", result.stdout, result.stderr);
            assert!(
                !both.contains("[Advisory: do not poll]") && !both.contains("Do not poll:"),
                "{command:?}"
            );
        }
    }
}

#[test]
fn common_json_is_one_line_with_the_expected_endpoint() {
    let (ws, _) = start("briefjson");
    let result = run_ta(&ws, &["locate", "--json"]);
    assert!(result.is_success(), "{}", result.stderr);
    assert!(result.json()["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["agent"] == "worker"));
    assert_eq!(result.stdout.lines().count(), 1);
}

#[test]
fn compact_receipts_have_a_new_minor_release() {
    let ws = TestWorkspace::new("briefversion");
    let version = env!("CARGO_PKG_VERSION");
    let result = run_ta(&ws, &["--version"]);
    assert!(result.is_success());
    assert_eq!(result.stdout.trim(), format!("team-agent {version}"));
    let package: Value = serde_json::from_str(include_str!("../../../../../package.json")).unwrap();
    assert_eq!(package["version"], version);
    let dependencies = package["optionalDependencies"].as_object().unwrap();
    for target in ["darwin-arm64", "darwin-x64", "linux-x64"] {
        let name = format!("cli-{target}");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/platform-packages")
            .join(&name)
            .join("package.json");
        let platform: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let key = format!("@team-agent/{name}");
        assert_eq!(platform["name"], key);
        assert_eq!(platform["version"], version);
        assert_eq!(dependencies[&key], version);
    }
    let release = (
        env!("CARGO_PKG_VERSION_MAJOR").parse::<u32>().unwrap(),
        env!("CARGO_PKG_VERSION_MINOR").parse::<u32>().unwrap(),
    );
    assert!(
        release >= (0, 8),
        "breaking CLI output requires at least 0.8.0, got {version}"
    );
}
