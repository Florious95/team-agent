//! A contract seat whose startup committed with its session observation deferred is observed
//! again before any restart decision that needs its session (capture first): while its composer
//! shows ready, restart finds positive native session evidence without opening a dialog, binds the session the
//! seat really holds, and resumes that session. It never decides `restart_mode: fresh` for a seat
//! whose session it could still observe, and it never types the inspection into a composer that
//! is not ready.
//!
//! Fixture: the contract seat lab in `support/contract_tui.rs` (a real tmux server, a stand-in Codex
//! TUI in the seat's pane, the committed native startup with its observation deferred), with the
//! seat's history recorded in its framework row.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/contract_tui.rs"]
mod contract_tui;

use contract_tui::{Composer, History, Lab, FRESH, OWN, SEAT};
use serde_json::{json, Value};
use std::fs;
use team_agent_contract::host::process::{sample_process, ProcessState};

/// Not a test of its own: the pane process of the lab. Without the lab's operands it returns at once.
#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() {
    contract_tui::fake_codex_tui_main();
}

#[test]
// Contract TUI input profiles are declared for macOS only; elsewhere the launch refuses with ProfileUnavailable.
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "contract TUI input profiles are declared for macOS only"
)]
fn r_preserve_restart_observes_a_deferred_seat_again_and_resumes_the_session_it_holds() {
    let lab = Lab::new("ready", Composer::Ready, History::Worked);
    let screen = lab.server.capture(&lab.pane);
    let rule = "─".repeat(120);
    assert!(
        screen.contains(&format!(
            "{rule}\n{}\n{rule}\n  {OWN}\n  ← for agents · ? for shortcuts",
            contract_tui::READY
        )),
        "preserve restart requires the complete live native footer: {screen}"
    );
    let receipt = lab.restart();
    let evidence = lab.evidence(&receipt);
    let agents = receipt["agents"].as_array().cloned().unwrap_or_default();
    assert!(
        receipt["ok"] == json!(true)
            && agents.len() == 1
            && agents[0]["agent_id"] == json!(SEAT)
            && agents[0]["restart_mode"] == json!("resumed")
            && agents[0]["session_id"] == json!(OWN),
        "restart capture-first contract: a seat with history whose startup observation was deferred is observed \
         again before the decision while its composer shows ready, so `--session preserve` resumes the session \
         it holds ({OWN}): ok, restart_mode resumed, session_id {OWN}; never restart_mode fresh with a new \
         native session; {evidence}"
    );
    assert!(
        !lab.inputs().contains("/status"),
        "restart or capture typed a status command into the seat"
    );
    let current = lab.seat().expect("the restarted seat");
    assert_eq!(
        current.session.as_ref().map(|binding| binding.native_session.as_str().to_owned()).as_deref(),
        Some(OWN),
        "restart capture-first contract: the new generation is bound to the session the seat held; {evidence}"
    );
    assert!(
        current.identity.generation.0 == 2 && !std::fs::read_to_string(lab.state.join("launches.log")).unwrap().contains(FRESH),
        "restart capture-first contract: exactly one new generation, and no fresh native session is ever launched; \
         {evidence}"
    );
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "contract Codex input profile is declared for macOS"
)]
fn r_fresh_codex_start_leaves_the_composer_available_and_binds_only_its_own_session() {
    use team_agent::contract_runtime::{backend, config::RoleConfig, prompt::Prompt};
    use team_agent_contract::{
        contract::types::{ProviderId, SeatId},
        host::digest,
    };
    let lab = Lab::new("fresh", Composer::Ready, History::Worked);
    std::fs::write(lab.state.join("tabbed-status"), "").unwrap();
    let body = "Review proposed changes.";
    let role = RoleConfig {
        id: SeatId::new("reviewer").unwrap(),
        provider: ProviderId::new("codex_tui").unwrap(),
        source: lab
            .root
            .join(".team")
            .join(contract_tui::TEAM)
            .join("agents/reviewer.md"),
        role: "reviewer".into(),
        model: "first-model".into(),
        effort: None,
        bypass: false,
        cli_args: vec![],
        body: body.into(),
        prompt: Prompt {
            text: body.into(),
            sha256: digest(body.as_bytes()),
            sources: vec![],
        },
    };
    std::fs::write(&role.source, body).unwrap();
    let (_, record) = backend::start(&lab.root, contract_tui::TEAM, &role, &[])
        .expect("fixture launches the fresh provider");
    let bytes = lab.inputs();
    assert!(
        !bytes.contains("/status"),
        "fresh startup typed /status and opened a composer-less dialog: {bytes:?}"
    );
    let pane = &record
        .target
        .physical
        .as_ref()
        .expect("new physical carrier")
        .pane;
    assert!(
        lab.server.capture(pane).contains(contract_tui::READY),
        "fresh composer not available"
    );
    assert_eq!(
        record
            .target
            .session
            .as_ref()
            .map(|binding| binding.native_session.as_str()),
        Some(FRESH),
        "bind the fresh process's native session, never the existing worker in the same cwd: {:?}",
        record.failure
    );
}

fn leader_pane(lab: &Lab, name: &str) -> String {
    // A leader is not a spare window in the worker-owned session.
    lab.server
        .ok(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-s",
            name,
            "-c",
            lab.root.to_str().unwrap(),
            "/bin/sh",
        ])
        .trim()
        .to_owned()
}

fn launch(lab: &Lab, pane: &str, tag: &str, args: &str) {
    let line = format!("'{}' {args} --team {} --json > {tag}.out 2> {tag}.err; echo $? > {tag}.tmp; mv {tag}.tmp {tag}.rc",
        env!("CARGO_BIN_EXE_team-agent"), contract_tui::TEAM);
    lab.server.ok(&["send-keys", "-t", pane, "-l", &line]);
    lab.server.ok(&["send-keys", "-t", pane, "Enter"]);
}

fn reply(lab: &Lab, tag: &str) -> (i32, Value) {
    let rc = lab.root.join(format!("{tag}.rc"));
    contract_tui::wait_for(tag, || rc.is_file());
    let code = fs::read_to_string(rc).unwrap().trim().parse().unwrap();
    let stdout = fs::read_to_string(lab.root.join(format!("{tag}.out"))).unwrap();
    let stderr = fs::read_to_string(lab.root.join(format!("{tag}.err"))).unwrap();
    let value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{tag}: {e}: {stdout} {stderr}"));
    (code, value)
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "contract Codex input profile is declared for macOS"
)]
fn member_readiness_counts_a_running_contract_worker_with_a_captured_session() {
    use contract_tui::TEAM;
    let lab = Lab::new("mcp-ready", Composer::Ready, History::Worked);
    // The resumed provider starts its native tool server with the new
    // generation's coordinates. Authorization still requires its live ancestry.
    fs::write(lab.state.join("serve"), format!(r#"
while [ ! -f status-identity ]; do sleep 0.05; done
read -r instance generation < status-identity
'{}' contract-mcp --workspace "$PWD" --team {TEAM} --seat {SEAT} --instance "$instance" --generation "$generation" < status-request.jsonl > status.out 2> status.err
echo $? > status.tmp
mv status.tmp status.rc
"#, env!("CARGO_BIN_EXE_team-agent"))).unwrap();
    let resumed = lab.restart();
    assert_eq!(resumed["ok"], true, "{resumed}");
    let seat = lab.seat().unwrap();
    assert_eq!(seat.session.unwrap().native_session.as_str(), OWN);
    let live = seat.physical.unwrap();
    assert_eq!(sample_process(&live.process), ProcessState::Alive);
    assert_eq!(
        lab.server
            .ok(&["display-message", "-p", "-t", &live.pane, "#{pane_dead}"])
            .trim(),
        "0"
    );

    let pane = leader_pane(&lab, "generic");
    launch(&lab, &pane, "claim", "claim-leader");
    let (code, claim) = reply(&lab, "claim");
    assert_eq!(code, 0, "{claim}");
    assert_eq!(claim["ok"], true);
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"lab","version":"1"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_team_status","arguments":{}}}),
    ];
    let mut stream = String::new();
    for request in requests {
        stream.push_str(&request.to_string());
        stream.push('\n');
    }
    fs::write(lab.root.join("status-request.jsonl"), stream).unwrap();
    let identity = lab.root.join("identity.tmp");
    fs::write(
        &identity,
        format!(
            "{} {}\n",
            seat.identity.instance.as_str(),
            seat.identity.generation.0
        ),
    )
    .unwrap();
    fs::rename(identity, lab.root.join("status-identity")).unwrap();
    let rc = lab.root.join("status.rc");
    contract_tui::wait_for("worker tool server", || rc.is_file());
    assert_eq!(
        fs::read_to_string(rc).unwrap().trim(),
        "0",
        "{}",
        fs::read_to_string(lab.root.join("status.err")).unwrap()
    );
    let output = fs::read_to_string(lab.root.join("status.out")).unwrap();
    let responses: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses.len(), 3, "{output}");
    let wire = &responses[2];
    assert_eq!(wire["id"], 3, "{wire}");
    assert_ne!(wire["result"]["isError"], true, "{wire}");
    let status: Value =
        serde_json::from_str(wire["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["team_key"], TEAM, "{status}");
    assert_eq!(
        status["teams"][TEAM]["leader_receiver"]["status"],
        "attached"
    );
    assert_eq!(
        status["teams"][TEAM]["leader_receiver"]["pane_id"],
        pane.trim()
    );
    assert_eq!(status["teams"][TEAM]["agents"][SEAT]["session_id"], OWN);
    assert_eq!(status["agents"][SEAT]["status"], "running");
    assert_eq!(
        status["ready"], true,
        "live worker with captured session; not_ready={}",
        status["not_ready"]
    );
    assert!(status["not_ready"].is_null());
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "contract Codex input profile is declared for macOS"
)]
fn reset_cannot_discard_a_live_seat_after_a_confirmed_takeover_during_admission() {
    use contract_tui::{write_executable, TEAM};

    let lab = Lab::new("reset-claim", Composer::Ready, History::None);
    let first = leader_pane(&lab, "first");
    let next = leader_pane(&lab, "next");
    let confirmed = |(code, receipt): (i32, Value)| {
        assert!(code == 0 && receipt["ok"] == true, "{receipt}");
        receipt
    };
    launch(&lab, &first, "claim", "claim-leader --confirm");
    confirmed(reply(&lab, "claim"));
    let original_seat = lab.seat().unwrap().identity;

    // Hold the first version probe after reset's initial idle check. A marker alone
    // lets reset finish admission and pin ownership before the takeover commits.
    let wrapper = lab.root.join("wrappers/codex");
    let marker = lab.root.join("admitting");
    let release = lab.root.join("resume-admission");
    let original = fs::read_to_string(&wrapper).unwrap();
    write_executable(
        &wrapper,
        &format!(
            r#"#!/bin/sh
if [ "$1" = --version ] && [ ! -f '{release}' ]; then
    : > '{marker}'
    n=0
    while [ ! -f '{release}' ]; do
        n=$((n + 1))
        [ "$n" -lt 400 ] || exit 1
        sleep 0.05
    done
fi
{original}"#,
            marker = marker.display(),
            release = release.display()
        ),
    );
    launch(
        &lab,
        &first,
        "reset",
        &format!("agent reset {SEAT} --discard-session"),
    );
    contract_tui::wait_for("reset admission", || {
        marker.is_file() || lab.root.join("reset.rc").is_file()
    });
    // Even if the claim fails, unblock reset before checking either result.
    let takeover = marker.is_file().then(|| {
        launch(&lab, &next, "takeover", "claim-leader --confirm");
        reply(&lab, "takeover")
    });
    fs::write(&release, []).unwrap();
    let (code, receipt) = reply(&lab, "reset");
    let takeover = confirmed(takeover.expect("reset never reached admission"));
    assert_eq!(takeover["reason"], "confirmed_takeover", "{takeover}");
    assert!(
        code != 0
            && receipt["ok"] == false
            && receipt["error"]
                .as_str()
                .is_some_and(|s| s.contains("workspace topology caller ownership")),
        "reset must refuse the previous owner: {receipt}"
    );

    let state: Value =
        serde_json::from_slice(&fs::read(lab.root.join(".team/runtime/state.json")).unwrap())
            .unwrap();
    for key in ["team_owner", "leader_receiver"] {
        assert_eq!(
            state["teams"][TEAM][key]["pane_id"], next,
            "confirmed takeover must persist"
        );
    }
    assert_eq!(sample_process(&lab.process), ProcessState::Alive);
    let seat = lab.seat().unwrap();
    assert_eq!(seat.identity, original_seat);
    assert_eq!(seat.physical.unwrap().pane, lab.pane);
    let rows = lab.rows();
    assert_eq!(rows.len(), 2, "both worker projections must survive");
    for (copy, row) in rows {
        assert!(
            row["status"] == "running" && row["generation"] == 1 && row["pane_id"] == lab.pane,
            "reset must preserve the original worker in {copy}: {row}"
        );
    }
}

#[test]
fn r_executed_start_distinguishes_role_from_task_in_cli_receipts() {
    let lab = Lab::new("note", Composer::Ready, History::Worked);
    for machine in [true, false] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_team-agent"));
        cmd.env_clear()
            .current_dir(&lab.root)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", lab.root.join("home"))
            .env("TMPDIR", "/tmp")
            .args(["start", SEAT, "--team", contract_tui::TEAM, "--workspace"])
            .arg(&lab.root);
        if machine {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        assert!(
            out.status.success(),
            "expected successful repeated start: {text} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let note = if machine {
            let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            receipt["task_note"].as_str().unwrap().to_ascii_lowercase()
        } else {
            text.clone()
        };
        assert!(
            note.contains("no task sent. use team-agent send agent message."),
            "{text}"
        );
        assert!(!note.contains("--prompt"), "{text}");
    }
}

#[test]
fn g_a_deferred_seat_whose_composer_is_not_ready_is_never_typed_into_and_keeps_its_pane() {
    let lab = Lab::new("busy", Composer::Busy, History::Worked);
    let receipt = lab.restart();
    let evidence = lab.evidence(&receipt);
    assert!(
        !lab.inputs().contains("/status"),
        "seat lifecycle contract: the session inspection is never typed into a composer that is not ready; {evidence}"
    );
    assert!(
        receipt["ok"] != json!(true),
        "a seat that cannot be observed is not restarted as if it could; {evidence}"
    );
    let panes = lab.server.panes();
    assert!(
        panes
            .lines()
            .any(|line| line == format!("{SEAT} {} {} 0", lab.pane, lab.pid))
            && sample_process(&lab.process) == ProcessState::Alive,
        "the seat's pane and process are unchanged; {evidence}"
    );
    assert_eq!(
        lab.seat().map(|seat| seat.identity.generation.0),
        Some(1),
        "no new generation was created; {evidence}"
    );
}
