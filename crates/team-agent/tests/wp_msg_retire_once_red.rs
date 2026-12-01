#![cfg(unix)]
//! D-2: metadata-only markers make successful, otherwise invisible retirement
//! attempts observable. The empty process listing cannot signal any PID.
#[path = "fixtures/wp_msg/rig.rs"]
mod rig;
use rig::{Adapter, Rig};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

// B0 os_probe.rs:27: a send completing strictly inside this window cannot
// have lost even a never-scheduled shim to the discovery child's watchdog.
const PROBE_KILL_DEADLINE: Duration = Duration::from_millis(900);
const MAX_ATTEMPTS: usize = 5;

const DISCOVERY: &str = r#"#!/bin/sh
printf 'begin\n' >> "$WP_ROOT/probes"
if [ "$#" != 2 ] || [ "$1" != -axo ] || [ "$2" != 'pid=,command=' ]; then
    printf 'UNEXPECTED %s\n' "$*" >> "$WP_ROOT/probes"
    exit 81
fi
state=w1_empty
for segment in "$WP_ROOT"/w1/.team/inbox/*/*/*.jsonl; do
    if [ -s "$segment" ]; then state=w1_committed; break; fi
done
printf '%s\n' "$state" >> "$WP_ROOT/probes"
"#;

fn attempt(split: bool) -> Result<Vec<String>, String> {
    let rig = Rig::new();
    let w2 = rig.workspace("w2");
    let w1 = if split {
        rig.workspace("w1")
    } else {
        w2.clone()
    };
    fs::write(w2.join(".team/runtime/coordinator.json"), "{}").unwrap();
    fs::write(rig.root.join("probes"), "").unwrap();
    rig.shim("ps", DISCOVERY);
    let address = |w: &Path, who: &str| format!("{}::alpha/{who}", w.display());
    let to = format!("{},{}", address(&w1, "r1"), address(&w2, "r2"));
    let start = Instant::now();
    let res = rig.send(Adapter::Cli, &to, "retirement witness", true, None, false);
    let elapsed = start.elapsed();
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["status"], "stored");
    assert_eq!(res["results"].as_array().unwrap().len(), 2);
    for (i, (w, seat)) in [(&w1, "r1"), (&w2, "r2")].into_iter().enumerate() {
        let row = &res["results"][i];
        assert_eq!(row["ok"], true, "{row}");
        assert_eq!(row["stored"], true);
        assert_eq!(row["recipient"], seat);
        let records = rig.messages(w, seat);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["content"], "retirement witness");
        assert_eq!(records[0]["recipient"], seat);
        assert!(row["message_id"].is_string());
        assert_eq!(records[0]["message_id"], row["message_id"]);
    }
    let log = fs::read_to_string(rig.root.join("probes")).unwrap();
    assert!(
        log.lines()
            .all(|s| matches!(s, "begin" | "w1_empty" | "w1_committed")),
        "rig: unexpected ps invocation: {log}"
    );
    let begins = log.lines().filter(|s| *s == "begin").count();
    let states: Vec<_> = log
        .lines()
        .filter(|s| *s != "begin")
        .map(str::to_owned)
        .collect();
    if elapsed >= PROBE_KILL_DEADLINE || states.len() != begins {
        return Err(format!(
            "send={elapsed:?}, begins={begins}, states={states:?}"
        ));
    }
    assert!(!states.is_empty(), "rig: no W2 discovery in a valid send");
    Ok(states)
}

fn observed(split: bool) -> Vec<String> {
    let mut invalid = Vec::new();
    for _ in 0..MAX_ATTEMPTS {
        match attempt(split) {
            Ok(states) => return states,
            Err(evidence) => {
                eprintln!("rig: discarding incomplete or slow sample: {evidence}");
                invalid.push(evidence);
            }
        }
    }
    panic!(
        "rig: no complete sub-deadline discovery sample after {MAX_ATTEMPTS} fresh sends: {invalid:?}"
    );
}
#[test]
fn one_retirement_for_two_recipients_in_the_same_workspace() {
    let n = observed(false).len();
    assert_eq!(n, 1, "expected 1 retirement attempt, observed {n}");
}
#[test]
fn second_workspace_retires_before_first_workspace_commits() {
    let log = observed(true);
    assert_eq!(log.len(), 1, "rig: expected one W2 discovery, got {log:?}");
    assert_eq!(
        log[0], "w1_empty",
        "W2 retirement saw W1 already committed; expected W1 empty"
    );
}
