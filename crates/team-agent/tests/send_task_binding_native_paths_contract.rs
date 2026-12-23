//! The two submission paths that do not type into a terminal record the task first as well: the
//! structured program interface and the file handoff to a native Pi leader. Written blind from
//! backend:delivery/a-task-is-open-for-its-recipient-from-before-submission-until-a-result-is-stored.
//!
//! A leader files no reports in these fixtures, so its set is observed as the task id in its durable
//! task record, which holds no trace of a task that was never recorded.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/task_rig.rs"]
mod task_rig;
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use task_rig::hermetic::proc_guard::FixtureGroup;
use task_rig::task_report::{self, context_path, set_mode};
use task_rig::{finish, wait_until, Gate, Rig, TEAM};
use team_agent_contract::host::process::process_birth_identity;

fn names_task(record: &Path, task: &str) -> bool {
    fs::read_to_string(record).is_ok_and(|text| text.contains(&format!("\"{task}\"")))
}

// ── Native Pi leader: a file handoff that is not acknowledged yet ───────────

#[test]
fn a_pending_handoff_to_a_native_pi_leader_is_recorded_first_and_kept() {
    let rig = Rig::new("pi-leader");
    let (pane, pid) = rig.spawn("pi-leader");
    let birth = process_birth_identity(pid).unwrap();
    let owner = "fixture-pi-leader";
    let handoff = rig
        .root
        .join(".team/runtime/pi")
        .join(TEAM)
        .join("leader")
        .join(format!("native-{:x}", Sha256::digest(owner.as_bytes())));
    fs::create_dir_all(&handoff).unwrap();
    // The capability of a live Pi 1.6 that never picks the handoff up.
    fs::write(
        handoff.join("capability.json"),
        json!({"version": "1.6.0", "protocol": 1, "pid": pid, "owner": owner, "epoch": 1,
            "pane": pane, "carrierBirth": birth})
        .to_string(),
    )
    .unwrap();
    rig.mutate(|state| {
        let team = &mut state["teams"][TEAM];
        team["leader"] = json!({"pane_id": pane, "pane_pid": pid});
        team["leader_receiver"] = json!({"mode": "direct_tmux", "status": "attached", "provider": "pi",
            "leader_session_uuid": owner, "owner_epoch": 1, "pane_id": pane, "pane_pid": pid,
            "pane_birth_identity": birth, "tmux_socket": rig.socket});
    });
    let record = context_path(&rig.root, TEAM, "leader");
    let args = [
        "send",
        "leader",
        "do K",
        "--team",
        TEAM,
        "--task",
        "PI-K",
        "--detail",
        "--json",
        "--workspace",
        rig.root.to_str().unwrap(),
    ];
    let child = rig.command(&args, Gate::Pass).spawn().unwrap();
    wait_until("the handoff file appears", || {
        fs::read_dir(&handoff)
            .unwrap()
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "ready"))
    });
    assert!(
        names_task(&record, "PI-K"),
        "recorded before the handoff is published"
    );
    let sent = finish(child).assert_phase("native_pending");
    assert_eq!(sent.body["message_id"], rig.frame("leader", "do K")["message_id"]);
    assert!(names_task(&record, "PI-K"), "a pending handoff is not taken back");
}

// ── Structured program interface ────────────────────────────────────────────

/// A structured seat whose relay is gone: the message is provably not submitted.
#[test]
fn an_unreachable_structured_seat_keeps_no_task() {
    let ws = temp_workspace::TempWorkspace::new("task", "rpc");
    fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    let publication = team_agent::pi_rpc::prepare(ws.path(), "current", "echo").unwrap();
    let carrier = FixtureGroup::presence(ws.path(), Duration::from_secs(60));
    let birth = process_birth_identity(carrier.id()).unwrap();
    let state = json!({"active_team_key": "current", "teams": {"current": {
        "team_key": "current", "team_id": "current", "status": "running",
        "tmux_socket": ws.join("dead"), "session_name": "team-current",
        "agents": {"echo": {"provider": "pi", "status": "running", "window": "echo", "pane_id": "%3",
            "pane_pid": carrier.id(), "pane_birth_identity": birth, "station_instance_id": "instance-3",
            "cli_args": ["--mode", "rpc"], "pi_rpc": publication.marker}}}}});
    fs::write(ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let tmp = publication.marker.socket.ancestors().nth(2).unwrap();
    let sent = finish(
        Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .env_clear()
            .env("HOME", ws.path())
            .env("PATH", "/usr/bin:/bin")
            .env("TEAM_AGENT_TEST_TMP", tmp)
            .env("TMPDIR", tmp)
            .current_dir(ws.path())
            .args([
                "send", "echo", "do K", "--team", "current", "--task", "K", "--detail", "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
    .assert_phase("not_attempted");
    assert_eq!(sent.body["status"], json!("stored"), "{}", sent.text);
    let report = json!({"status": "success", "summary": "unrelated work"});
    task_report::call(ws.path(), "current", "echo", report).assert_filed("manual");
}

/// The scripted Codex of the M39 suite, which can hold its answer to thread/queue/add.
struct Codex {
    root: PathBuf,
    workspace: PathBuf,
    frontend: Option<FixtureGroup>,
}

impl Codex {
    fn launch() -> Self {
        let root = PathBuf::from(format!("/tmp/task-codex-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for name in ["w", "h", "b", "t", "codex-home"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        let queue = "        if method == \"thread/queue/add\":\n";
        let script = include_str!("fixtures/m39/fake_codex.py");
        assert_eq!(script.matches(queue).count(), 1, "FIXTURE: fake_codex.py changed");
        let held = format!(
            "{queue}            while os.path.exists(os.path.join(HERE, \"hold\")):\n                time.sleep(0.02)\n"
        );
        let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|directory| directory.join("python3"))
            .find(|path| path.is_file())
            .expect("python3 for the scripted codex");
        let script = format!("#!{} -I\n{}", python.display(), script.replace(queue, &held));
        for (name, body) in [("codex", script.as_str()), ("tmux", "#!/bin/sh\nexit 1\n")] {
            fs::write(root.join("b").join(name), body).unwrap();
            set_mode(&root.join("b").join(name), 0o755);
        }
        let mut codex = Self {
            workspace: root.join("w").canonicalize().unwrap(),
            root,
            frontend: None,
        };
        let mut command = codex.command(&[
            "codex",
            "--mode",
            "app-server",
            "--host",
            "process",
            "--jsonl-envelope",
        ]);
        command.stderr(Stdio::null());
        let mut frontend = FixtureGroup::spawn(&mut command, &codex.root, Duration::from_secs(110));
        let stdout = frontend.stdout.take().unwrap();
        codex.frontend = Some(frontend);
        let streaming = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&streaming);
        std::thread::spawn(move || {
            for _ in BufReader::new(stdout).lines().map_while(Result::ok) {
                seen.store(true, Ordering::Relaxed);
            }
        });
        wait_until("the structured leader is attached and live", || {
            streaming.load(Ordering::Relaxed) && codex.team().is_some() && codex.located()
        });
        codex
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .env_clear()
            .env("HOME", self.root.join("h"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.root.join("b").display()),
            )
            .env("TMPDIR", self.root.join("t"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("t"))
            .env("CODEX_HOME", self.root.join("codex-home"))
            .current_dir(&self.workspace)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// The attached leader's team key and host process.
    fn team(&self) -> Option<(String, Option<u64>)> {
        let state = fs::read(self.workspace.join(".team/runtime/state.json")).ok()?;
        let state: Value = serde_json::from_slice(&state).ok()?;
        state["teams"].as_object()?.iter().find_map(|(key, team)| {
            let receiver = &team["leader_receiver"];
            (receiver["status"] == "attached").then(|| (key.clone(), receiver["host_pid"].as_u64()))
        })
    }

    fn located(&self) -> bool {
        let out = self.command(&["locate", "--json"]).output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).is_ok_and(|value| {
            value["endpoints"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|endpoint| endpoint["agent"] == "leader" && endpoint["host"] == "process")
        })
    }

    fn send(&self, args: &[&str]) -> Child {
        let mut argv = vec!["send", "leader", "--detail", "--json"];
        argv.extend(args);
        self.command(&argv).spawn().unwrap()
    }

    fn queued(&self, needle: &str) -> bool {
        fs::read_to_string(self.root.join("b/codex.log"))
            .unwrap_or_default()
            .lines()
            .any(|line| line.contains("thread/queue/add") && line.contains(needle))
    }
}

impl Drop for Codex {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.root.join("b/hold"));
        let host = self.team().and_then(|(_, pid)| pid);
        self.frontend.take();
        // The host outlives its frontend and closes its own children on SIGTERM.
        if let Some(pid) = host {
            let kill = |signal: &str| {
                Command::new("/bin/kill")
                    .args([signal, &pid.to_string()])
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            };
            kill("-TERM");
            for _ in 0..100 {
                if !kill("-0") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if kill("-0") {
                kill("-KILL");
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_structured_submission_is_recorded_before_the_program_receives_it() {
    let codex = Codex::launch();
    let (team, _) = codex.team().unwrap();
    let record = context_path(&codex.workspace, &team, "leader");
    fs::write(codex.root.join("b/hold"), "").unwrap();
    let child = codex.send(&["--task", "RPC-K", "--message-id", "rpc-k-1", "RPC_K_BODY"]);
    wait_until("the program receives the submission", || {
        codex.queued("RPC_K_BODY") || codex.queued("rpc-k-1")
    });
    assert!(
        names_task(&record, "RPC-K"),
        "recorded before the program even answered"
    );
    fs::remove_file(codex.root.join("b/hold")).unwrap();
    let sent = finish(child);
    assert_eq!(
        (sent.code, &sent.body["live"]),
        (0, &json!(true)),
        "{}",
        sent.text
    );
    assert!(names_task(&record, "RPC-K"));
}
