#![cfg(unix)]

use serde_json::{json, Value};
use std::process::Command;

#[test]
fn legacy_restart_postflight_commits_and_partitions_the_mixed_cohort() {
    use std::io::Write;
    let out = Command::new("python3")
        .env("TMPDIR", std::env::temp_dir())
        .args([
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/wp_t2/run.py"),
            env!("CARGO_BIN_EXE_team-agent"),
        ])
        .output()
        .expect("G1-G6 fixture driver");
    assert!(
        out.status.success(),
        "G1-G6 rig failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run: Value = serde_json::from_slice(&out.stdout).expect("G1-G6 driver JSON");
    let receipt = &run["receipt"];
    let events = run["events"].as_array().expect("G1-G6 event array");
    assert_eq!(
        run["rotated"], true,
        "G1-G6 owner-stamp barrier: {receipt} {events:?}"
    );
    assert_eq!(run["errors"], json!([]), "G4 fixture: {}", run["errors"]);
    let select =
        |kind: &str| -> Vec<&Value> { events.iter().filter(|e| e["event"] == kind).collect() };
    let post = select("restart.resume_postflight");
    let fresh = "a-fresh";
    let good = "b-good";
    let conflict = "e-conflict";
    let recover = "c-recover";
    let missing = "d-missing";
    let broken = "z-broken";
    assert_eq!(
        post.iter().map(|e| &e["agent_id"]).collect::<Vec<_>>(),
        [good, recover, recover, missing, missing, conflict],
        "G1-G5 postflight order/count {receipt}"
    );
    for (seat, group) in [
        (fresh, "G1"),
        (good, "G2"),
        (conflict, "G3"),
        (recover, "G4"),
        (missing, "G5"),
        (broken, "G6"),
    ] {
        let resumed = ![fresh, broken].contains(&seat);
        let dec = events
            .iter()
            .position(|e| e["event"] == "restart.resume_decision" && e["worker_id"] == seat)
            .expect("G1-G6 missing admission decision");
        assert_eq!(
            events[dec]["decision"],
            if resumed { "resume" } else { "fresh_start" },
            "{group} wrong decision"
        );
        if resumed {
            assert_eq!(
                events[dec]["session_id"], run["ids"][seat],
                "{group} admitted SID"
            );
            assert!(
                events[..dec]
                    .iter()
                    .all(|e| e["event"] != "restart.resume_postflight"),
                "{group} observed before admission"
            );
            let argv = run["args"][seat]
                .as_array()
                .unwrap_or_else(|| panic!("{group} shim not invoked for {seat}: {}", run["args"]));
            assert!(
                argv.windows(2)
                    .any(|v| v[0] == "--resume" && v[1] == run["ids"][seat]),
                "{group} shim did not resume own SID"
            );
        }
    }
    let root = run["root"].as_str().expect("G1-G6 fixture root");
    let projects = &run["projects"];
    let exact = &run["exact"];
    let log = format!("{root}/w/.team/logs/events.jsonl");
    let tuples = [
        (good, true, false, json!(true), json!(good)),
        (recover, false, false, Value::Null, Value::Null),
        (recover, true, true, json!(true), json!(recover)),
        (missing, false, false, Value::Null, Value::Null),
        (missing, false, true, Value::Null, Value::Null),
        (conflict, true, false, json!(false), json!("intruder")),
    ];
    for (e, (seat, exists, again, identity, embedded)) in post.into_iter().zip(tuples) {
        let paths = if !again {
            json!([format!("{root}/h/old/{seat}.jsonl"), projects, log])
        } else if exists {
            json!([exact, projects, log])
        } else {
            json!([projects, log])
        };
        assert_eq!(
            (
                &e["session_id"],
                &e["exists"],
                &e["recaptured"],
                &e["identity_ok"],
                &e["embedded_agent_id"],
                &e["checked_paths"]
            ),
            (
                &run["ids"][seat],
                &json!(exists),
                &json!(again),
                &identity,
                &embedded,
                &paths
            ),
            "G2-G5 {seat} event"
        );
    }
    let trace = run["trace"].as_array().expect("G4 trace array");
    let mut transitions = Vec::new();
    for t in trace {
        let r = &t["row"];
        transitions.push(json!([
            t["probes"],
            t["assigned"],
            r["session_id"],
            r["_pending_session_id"],
            r["rollout_path"] == *exact
        ]));
    }
    writeln!(
        std::io::stderr().lock(),
        "G4 FIFO opens [postflight_count, convergence_assigned, sid, pending, exact_path]: {}",
        json!(transitions)
    )
    .expect("G4 receipt trace");
    let first = &trace.first().expect("G4 first convergence open absent")["row"];
    assert!(
        trace[0]["probes"] == 1
            && trace[0]["assigned"] == false
            && first["_pending_session_id"] == run["ids"][recover],
        "G4 first save missing: {transitions:?}"
    );
    for k in [
        "session_id",
        "rollout_path",
        "captured_at",
        "captured_via",
        "attribution_confidence",
    ] {
        assert!(first[k].is_null(), "G4 first save stale {k}");
    }
    let last = trace.last().expect("G4 second open absent");
    let r = &last["row"];
    assert!(
        last["probes"] == 1
            && last["assigned"] == true
            && r["session_id"] == run["ids"][recover]
            && r["rollout_path"] == *exact
            && r["_pending_session_id"].is_null(),
        "G4 second save missing: {transitions:?}"
    );
    assert_eq!(
        r["captured_via"], "fs_watch",
        "G4 second save capture source"
    );
    assert_eq!(
        r["attribution_confidence"], "high",
        "G4 second save confidence"
    );
    assert!(
        r["captured_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .is_some(),
        "G4 second save timestamp"
    );
    let timeline: Vec<_> = events
        .iter()
        .filter_map(|e| match e["event"].as_str()? {
            "restart.resume_postflight" | "restart.agent_failed" => {
                Some(e["agent_id"].as_str().expect("G1-G6 event ID"))
            }
            "provider.session.converging" => Some("converge"),
            "restart.completed" => Some("done"),
            _ => None,
        })
        .collect();
    assert_eq!(
        timeline,
        [
            "converge", broken, good, recover, "converge", recover, missing, "converge", missing,
            missing, conflict, conflict, "done"
        ],
        "G1-G6 observation/failed/completed order"
    );
    assert_eq!(run["rc"], 1, "G6 partial restart exit");
    assert_eq!(
        receipt["status"], "partial_binding_incomplete",
        "G6 partial status without a caller pane"
    );
    assert_eq!(
        receipt["leader_bind_reason"], "caller_pane_missing",
        "G6 deterministic bind reason"
    );
    assert_eq!(
        receipt["coordinator"]["status"], "not_required",
        "G6 no coordinator"
    );
    assert_eq!(
        receipt["reason"], "restart_agent_failed",
        "G6 receipt: {receipt}"
    );
    assert_eq!(receipt["ok"], false, "G6 partial receipt");
    assert_eq!(
        receipt["agents"],
        json!([fresh, good, recover]),
        "G1-G6 survivors"
    );
    let completed = select("restart.completed");
    assert_eq!(completed.len(), 1, "G1-G6 completion count");
    assert_eq!(completed[0]["rc"], "partial", "G1-G6 completion");
    assert_eq!(
        completed[0]["successful_agents"], receipt["agents"],
        "G1-G6 completed survivors"
    );
    let failed = receipt["failed_agents"]
        .as_array()
        .expect("G6 failure list");
    assert_eq!(
        failed.iter().map(|f| &f["agent_id"]).collect::<Vec<_>>(),
        [broken, missing, conflict],
        "G6 failed-ID list"
    );
    for (i, f) in failed.iter().enumerate() {
        let id = f["agent_id"].as_str().expect("G6 failed seat");
        let row = &run["rows"][id];
        let error = &f["error"];
        assert_eq!(
            f["restart_mode"],
            if id == broken { "fresh" } else { "resumed" },
            "G3/G5/G6 receipt mode"
        );
        assert_eq!(
            f["decision"],
            if id == broken {
                "fresh_start"
            } else {
                "resume"
            },
            "G3/G5/G6 receipt decision"
        );
        assert_eq!(f["session_id"], run["ids"][id], "G3/G5/G6 receipt SID");
        assert!(
            f["action"]
                .as_str()
                .is_some_and(|s| s.contains(&format!("agent reset {id} --discard-session"))),
            "G3/G5/G6 receipt action"
        );
        assert!(
            row["restart_failed_at"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .is_some(),
            "G3/G5/G6 saved failure stamp"
        );
        if id == broken {
            assert!(
                error
                    .as_str()
                    .is_some_and(|s| s.contains("t2-fixture-spawn-rejected")),
                "G6 wrong injected failure: {error}"
            );
        } else {
            assert_eq!(
                error,
                if id == conflict {
                    "session_identity_mismatch_after_restart"
                } else {
                    "session_backing_store_missing_after_restart"
                },
                "G3/G5 incorrect failure"
            );
        }
        assert_eq!(
            f["phase"],
            if id == broken {
                "spawn"
            } else {
                "resume_postflight"
            },
            "G3/G5/G6 phase"
        );
        assert_eq!(row["restart_error"], *error, "G3/G5/G6 persisted error");
        assert!(
            row["pane_id"].is_null() && row["status"] == "failed",
            "G3/G5/G6 failed topology: {id}: {row}"
        );
        assert_eq!(
            completed[0]["failed_agents"][i],
            json!({"agent_id":id,"error":error,"phase":f["phase"]}),
            "G3/G5/G6 completion failure"
        );
    }
    for seat in [fresh, good, recover] {
        let row = &run["rows"][seat];
        assert!(
            row["status"] == "running" && row["pane_id"].is_string(),
            "G1/G2/G4 persisted survivor: {seat}"
        );
    }
    assert_eq!(
        run["rows"].as_object().expect("G6 persisted roster").len(),
        6,
        "G6 exact roster"
    );
    for seat in [fresh, good, recover, missing, conflict, broken] {
        for key in [
            "status",
            "restart_error",
            "session_id",
            "rollout_path",
            "_pending_session_id",
            "pane_id",
        ] {
            assert_eq!(
                run["top"][seat][key], run["rows"][seat][key],
                "G1-G6 saved projections: {seat}/{key}"
            );
        }
    }
    assert_eq!(
        run["rows"][good]["session_id"], run["ids"][good],
        "G2 original SID"
    );
    assert_eq!(
        run["rows"][good]["rollout_path"],
        format!("{root}/h/old/{good}.jsonl"),
        "G2 original backing"
    );
    assert_eq!(
        run["rows"][recover]["session_id"], run["ids"][recover],
        "G4 recovered SID"
    );
    for key in [
        "session_id",
        "rollout_path",
        "captured_at",
        "captured_via",
        "attribution_confidence",
    ] {
        assert!(
            run["rows"][missing][key].is_null(),
            "G5 stale persisted {key}"
        );
    }
    assert_eq!(
        run["rows"][recover]["rollout_path"], *exact,
        "G4 recovered backing"
    );
    assert_eq!(
        run["rows"][missing]["_pending_session_id"], run["ids"][missing],
        "G5 pending old SID"
    );
}
