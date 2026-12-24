//! 0.5.32 RED contract: restart recovery must not surface stale activity, and
//! old-endpoint-live claim convergence must preserve observed provenance.
//!
//! References:
//! - `.team/artifacts/restart-resumed-stale-activity-locate.md` §5 / §8.
//! - `.team/artifacts/c2-command-internalization-deletion-design.md` §10.
//!
//! User-visible contract:
//! - A new worker process cohort clears old activity/health/current-task facts.
//! - JSONL activity is fresh only if the transcript is newer than `spawned_at`.
//! - Unknown after clearing is not idle; fake READY is unknown/non-idle/non-busy;
//!   fresh post-spawn activity still works.
//! - A caller observed on the current `$TMUX` endpoint is not a fallback source.
//!
//! Real-machine R1 shape:
//! - A fake team starts with stale `working` / `BUSY` / `agent_health.WORKING`
//!   and an old current task id.
//! - Teardown then an eligible crash fixture lets `restart` create a fresh cohort.
//! - `status --json --detail` and human status must not re-surface the old task,
//!   must not classify the fake worker startup READY line as busy or idle, and
//!   must not write `activity.rationale="recent_provider_output"` solely from
//!   startup output.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/brief_probe.rs"]
pub mod brief_probe;
#[path = "support/hermetic.rs"]
mod hermetic_guard;

#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::params;
use serde_json::{json, Value};
use serial_test::serial;
use team_agent::state::persist::{load_runtime_state, save_runtime_state};

const TEAM: &str = "current";
const WORKER: &str = "helper";
const TEAM_SESSION: &str = "team-0532-current";
const OLD_MESSAGE_ID: &str = "msg_old_0532";

#[test]
#[serial(env)]
fn restart_clears_stale_working_activity_and_health_after_shutdown_keep_logs() {
    let case = CliRestartCase::new("r1-stale-working");
    case.write_team_spec();
    case.seed_running_state_with_stale_activity();

    // The CLI already runs in the workspace. Keep its out-of-pane stdio
    // bridge from looking like another --workspace process during teardown.
    let shutdown = case.run_ta(&["stop", "--team", TEAM, "--json"]);
    assert_eq!(
        json_output(&shutdown, "stop")["scope"]["workspace"],
        json!(case.workspace)
    );
    assert!(
        shutdown.status.success() || json_output(&shutdown, "stop")["steps"][0]["session_killed"] == true,
        "R1 setup: shutdown --keep-logs must reach the clean shutdown path before restart; output={}; tmux_log={}",
        output_text(&shutdown),
        case.tmux_log()
    );

    // Keep every stale activity/health/task fact until the actual spawn boundary.
    let mut crashed = case.read_state();
    crashed["agents"][WORKER]["status"] = json!("dead");
    crashed["agents"][WORKER]["explicit_stop"] = json!(false);
    crashed["teams"][TEAM]["agents"][WORKER] = crashed["agents"][WORKER].clone();
    save_runtime_state(&case.workspace, &crashed).expect("seed eligible crash with stale facts");
    let _coordinator = case.seed_healthy_coordinator();
    let restart = case.run_ta(&["restart", case.workspace_str(), "--team", TEAM, "--json"]);
    let restart_json = json_output(&restart, "R1 restart");
    assert!(
        restart.status.success()
            || matches!(
                restart_json.get("status").and_then(Value::as_str),
                Some("restarted" | "started" | "partial")
            ),
        "R1 setup: restart must create a fresh fake-worker cohort before stale fact assertions; output={}; tmux_log={}",
        output_text(&restart),
        case.tmux_log()
    );

    let respawned = case.read_state();
    let pane = respawned["agents"][WORKER]["pane_id"]
        .as_str()
        .expect("a physical worker");
    assert_ne!(
        pane, case.old_worker_pane,
        "restart must create a fresh worker pane"
    );
    // Drive the accepted probe with the real post-restart pane ID. Its command name is not activity evidence.
    brief_probe::install_native_tmux(
        &case.fake_bin,
        case.new_socket(),
        TEAM_SESSION,
        WORKER,
        pane,
        "team-agent",
    );
    let status = case.run_ta(&[
        "status",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--json",
        "--detail",
    ]);
    let status_json = json_output(&status, "R1 status");
    let status_node = status_json
        .get("nodes")
        .and_then(Value::as_array)
        .and_then(|nodes| {
            nodes
                .iter()
                .find(|node| node.get("name").and_then(Value::as_str) == Some(WORKER))
        })
        .unwrap_or_else(|| {
            panic!("R1 setup: status brief must include helper; json={status_json}")
        });
    let state = case.read_state();
    let worker = state
        .pointer("/agents/helper")
        .unwrap_or_else(|| panic!("R1 setup: canonical state must include helper; state={state}"));

    assert_ne!(
        worker.pointer("/activity/status").and_then(Value::as_str),
        Some("working"),
        "R1: fresh restart must not surface pre-shutdown activity.status=working; worker={worker}; state={state}"
    );
    assert_ne!(
        worker.get("worker_state").and_then(Value::as_str),
        Some("BUSY"),
        "R1: fresh restart must clear pre-shutdown worker_state=BUSY; worker={worker}; state={state}"
    );
    assert_ne!(
        worker.get("current_turn_message_id").and_then(Value::as_str),
        Some(OLD_MESSAGE_ID),
        "R1: fresh restart must clear stale current_turn_message_id/current task identity; worker={worker}; state={state}"
    );
    assert_eq!(
        status_node.get("activity").and_then(Value::as_str),
        Some("unknown"),
        "R1: neither stale facts nor a command name may provide activity after restart; status_node={status_node}"
    );

    let health = case.agent_health_row();
    assert!(
        health.as_ref().and_then(|row| row.status.as_deref()) != Some("WORKING")
            && health.as_ref().and_then(|row| row.status.as_deref()) != Some("IDLE")
            && health.as_ref().and_then(|row| row.current_task_id.as_deref()) != Some(OLD_MESSAGE_ID),
        "R1: matching agent_health observation must be cleared on the same spawn boundary and must not turn fake READY into idle; health={health:?}; status_json={status_json}"
    );
    assert_ready_is_not_idle(
        worker,
        health.as_ref(),
        "R1 CLI restart",
        &case.read_state(),
    );
    assert_eq!(
        status_node.get("runtime_status").and_then(Value::as_str),
        Some("running"),
        "R1: clearing stale activity must not make the freshly restarted fake worker stopped; status_node={status_node}; restart={restart_json}"
    );
    assert_eq!(
        status_node.get("activity").and_then(Value::as_str),
        Some("unknown"),
        "R1: a fake worker publishes no activity evidence; status_node={status_node}"
    );
    assert_eq!(
        status_node.get("health").and_then(Value::as_str),
        Some("unknown"),
        "R1: a terminal seat has no health evidence; status_node={status_node}"
    );

    let human = case.run_ta(&[
        "status",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--detail",
    ]);
    let human_text = output_text(&human);
    assert!(
        human_text.contains("runtime_status: running")
            && human_text.contains("activity: unknown")
            && !human_text.contains("activity: working")
            && !human_text.contains("activity: idle"),
        "R1: human status must render the same accepted English seven-field projection after restart; output={human_text}; status_json={status_json}"
    );
}

#[test]
#[serial(env)]
fn claim_old_endpoint_live_uses_current_tmux_observed_candidate_source() {
    let case = CliRestartCase::new("r4-old-live-candidate");
    case.write_team_spec();
    case.seed_old_endpoint_state_with_unrelated_live_server();

    let claim = case.run_ta(&[
        "claim-leader",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--confirm",
        "--json",
        "--detail",
    ]);
    let claim_json = json_output(&claim, "R4 claim-leader");
    let state = case.read_state();

    assert_eq!(
        claim_json
            .pointer("/topology_convergence/new_tmux_endpoint")
            .and_then(Value::as_str),
        Some(case.new_socket()),
        "R4 setup: claim must converge endpoint value to the caller's current $TMUX socket; json={claim_json}; state={state}; tmux_log={}",
        case.tmux_log()
    );
    assert_eq!(
        claim_json
            .pointer("/topology_convergence/candidate_source")
            .and_then(Value::as_str),
        Some("observed_target_endpoint"),
        "R4: old endpoint live with only unrelated sessions must still treat the current $TMUX caller pane as an observed_target_endpoint, not fallback_tmux_env; json={claim_json}; tmux_log={}",
        case.tmux_log()
    );
    assert_eq!(
        state
            .pointer("/topology_convergence/candidate_source")
            .and_then(Value::as_str),
        Some("observed_target_endpoint"),
        "R4: persisted topology convergence provenance must match the response; state={state}"
    );
}

struct CliRestartCase {
    env: hermetic_guard::HermeticTestEnv,
    receiver: Value,
    old_worker_pane: String,
    workspace: PathBuf,
    fake_bin: PathBuf,
}

impl CliRestartCase {
    fn new(tag: &str) -> Self {
        let env = hermetic_guard::HermeticTestEnv::for_subprocess_with_leader(tag);
        let workspace = env.root().to_path_buf();
        fs::create_dir_all(workspace.join(".team/runtime")).expect("create runtime dir");
        fs::create_dir_all(workspace.join("agents")).expect("create agents dir");
        let fake_bin = workspace.join("fake-bin");
        fs::create_dir_all(&fake_bin).expect("create fake bin dir");
        let mut tmux = Command::new(hermetic_guard::fixture_tmux_binary());
        env.configure_command(&mut tmux);
        let out = tmux
            .args([
                "display-message",
                "-p",
                "#{socket_path}\t#{pane_id}\t#{pane_pid}\t#{session_name}\t#{window_name}",
            ])
            .output()
            .expect("inspect fixture pane");
        assert!(out.status.success(), "{out:?}");
        let line = String::from_utf8(out.stdout).expect("pane metadata");
        let [socket, pane, pid, session, window]: [&str; 5] = line
            .trim_end()
            .split('\t')
            .collect::<Vec<_>>()
            .try_into()
            .expect("pane tuple");
        let pid = pid.parse::<u32>().expect("pane pid");
        let birth = team_agent_contract::host::process::process_birth_identity(pid)
            .expect("live pane carrier");
        let receiver = json!({
            "mode":"direct_tmux", "status":"attached", "provider":"codex",
            "pane_id":pane, "pane_pid":pid, "pane_birth_identity":birth,
            "session_name":session, "window_name":window, "tmux_socket":socket,
            "owner_epoch":7, "claimed_via":"claim-leader", "leader_session_uuid":"recovery-leader"
        });
        let mut tmux = Command::new(hermetic_guard::fixture_tmux_binary());
        env.configure_command(&mut tmux);
        let out = tmux
            .current_dir(&workspace)
            .args([
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-s",
                TEAM_SESSION,
                "-n",
                WORKER,
                "sleep",
                "90",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        use std::os::unix::fs::PermissionsExt;
        let tracer = fake_bin.join("tmux");
        fs::write(
            &tracer,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
exec '{}' "$@"
"#,
                workspace.join("tmux.log").display(),
                hermetic_guard::fixture_tmux_binary().display()
            ),
        )
        .unwrap();
        fs::set_permissions(tracer, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            old_worker_pane: text(&out.stdout).trim().to_owned(),
            receiver,
            env,
            workspace,
            fake_bin,
        }
    }

    fn workspace_str(&self) -> &str {
        self.workspace.to_str().expect("workspace utf8")
    }

    fn new_socket(&self) -> &str {
        self.receiver["tmux_socket"].as_str().unwrap()
    }

    fn write_team_spec(&self) {
        fs::write(
            self.workspace.join("TEAM.md"),
            format!(
                "---\nname: {TEAM}\nobjective: 0.5.32 restart recovery precision.\nprovider: fake\ndisplay_backend: none\n---\n\nTeam.\n"
            ),
        )
        .expect("write TEAM.md");
        fs::write(
            self.workspace.join("agents").join(format!("{WORKER}.md")),
            role_doc(),
        )
        .expect("write role doc");
        let spec = format!(
            r#"version: 1
team:
  name: "{team}"
  mode: "supervisor_worker"
  objective: "0.5.32 restart recovery precision"
  workspace: "{workspace}"
leader:
  id: "leader"
  role: "leader"
  provider: "codex"
  model: null
  tools: []
agents:
  - id: "{worker}"
    role: "helper"
    provider: "fake"
    model: "fake"
    auth_mode: "subscription"
    working_directory: "{workspace}"
    system_prompt:
      inline: "helper"
      file: null
    tools: []
    permission_mode: "restricted"
    dangerously_skip_permissions: false
    preferred_for: []
    avoid_for: []
    output_contract:
      format: "result_envelope_v1"
      required_fields: []
routing:
  default_assignee: "{worker}"
  rules: []
communication:
  protocol: "mcp_inbox"
  topology: "leader_centered"
  worker_to_worker: true
  ack_timeout_sec: 60
  result_format: "result_envelope_v1"
  message_store:
    sqlite: ".team/runtime/team.db"
    mirror_files: ".team/messages"
runtime:
  backend: "tmux"
  display_backend: "none"
  session_name: "{session}"
  auto_launch: true
  require_user_approval_before_launch: false
  max_active_agents: 1
  startup_order:
    - "{worker}"
  fast: false
  tick_interval_sec: 2
  push_min_interval_sec: 60
  stuck_timeout_sec: 300
context:
  state_file: "team_state.md"
  artifact_dir: ".team/artifacts"
  log_dir: ".team/logs"
tasks: []
"#,
            team = TEAM,
            workspace = self.workspace.display(),
            worker = WORKER,
            session = TEAM_SESSION
        );
        fs::write(self.workspace.join("team.spec.yaml"), &spec).expect("write root spec");
        let runtime_spec_dir = self.workspace.join(".team/runtime").join(TEAM);
        fs::create_dir_all(&runtime_spec_dir).expect("create runtime spec dir");
        fs::write(runtime_spec_dir.join("team.spec.yaml"), spec).expect("write runtime spec");
    }

    fn seed_running_state_with_stale_activity(&self) {
        use team_agent::tmux_backend::{RealCommandRunner, TmuxBackend};
        use team_agent::transport::{SessionName, Transport};
        let backend = TmuxBackend::with_runner_for_tmux_endpoint(
            Box::new(RealCommandRunner),
            self.new_socket(),
        );
        let mut worker = stale_busy_worker(reaped_child_pid());
        worker["pane_id"] = json!(self.old_worker_pane);
        backend
            .set_session_owner_with_generation(
                &SessionName::new(TEAM_SESSION),
                &self.workspace,
                TEAM,
                worker["spawned_at"].as_str().unwrap(),
            )
            .expect("own the pre-restart session");
        let state = base_state(
            &self.workspace,
            self.new_socket(),
            worker,
            self.receiver.clone(),
        );
        save_runtime_state(&self.workspace, &state).expect("seed stale activity state");
    }

    fn seed_old_endpoint_state_with_unrelated_live_server(&self) {
        let old = hermetic_guard::short_tmux_socket("unrelated");
        let mut tmux = Command::new(hermetic_guard::fixture_tmux_binary());
        self.env.configure_command(&mut tmux);
        let out = tmux
            .arg("-S")
            .arg(&old)
            .args([
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                "unrelated",
                "sleep",
                "90",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        self.env.register_owned_tmux_socket(&old);
        let mut receiver = self.receiver.clone();
        receiver["tmux_socket"] = json!(old);
        receiver["pane_pid"] = json!(reaped_child_pid());
        receiver
            .as_object_mut()
            .unwrap()
            .remove("pane_birth_identity");
        let mut worker = running_worker(reaped_child_pid());
        worker["pane_id"] = json!(self.old_worker_pane);
        let state = base_state(&self.workspace, old.to_str().unwrap(), worker, receiver);
        save_runtime_state(&self.workspace, &state).expect("seed old endpoint state");
    }

    fn seed_healthy_coordinator(&self) -> hermetic_guard::proc_guard::FixtureGroup {
        let workspace = team_agent::coordinator::WorkspacePath::new(self.workspace.clone());
        // M4: no SQLite message store fixture (MessageStore::open is retired).
        let identity = json!({
            "binary_path": cli_binary_path(),
            "binary_version": env!("CARGO_PKG_VERSION")
        })
        .to_string();
        let _identity = self
            .env
            .with_env("TEAM_AGENT_TEST_CALLER_BINARY_IDENTITY", &identity);
        let coordinator = hermetic_guard::spawn_owned_coordinator(&self.workspace);
        let pid = team_agent::coordinator::Pid::new(coordinator.id());
        team_agent::coordinator::write_coordinator_metadata(
            &workspace,
            pid,
            team_agent::coordinator::MetadataSource::Boot,
        )
        .expect("write coordinator metadata");
        fs::write(
            team_agent::coordinator::coordinator_pid_path(&workspace),
            pid.to_string(),
        )
        .expect("write coordinator pid");
        coordinator
    }

    fn agent_health_row(&self) -> Option<HealthRow> {
        // M4: the retired store is never created; an absent team.db has no health row.
        let db = self.workspace.join(".team/runtime/team.db");
        if !db.exists() {
            return None;
        }
        let conn =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("open team db");
        conn.query_row(
            "select status, current_task_id from agent_health where owner_team_id = ?1 and agent_id = ?2",
            params![TEAM, WORKER],
            |row| {
                Ok(HealthRow {
                    status: row.get(0)?,
                    current_task_id: row.get(1)?,
                })
            },
        )
        .ok()
    }

    fn run_ta(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        self.env.configure_command(&mut command);
        command.args(args).current_dir(&self.workspace).env(
            "PATH",
            format!(
                "{}:{}",
                self.fake_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        let output = command.output().expect("run team-agent");
        eprintln!(
            "$ team-agent {}\nexit={}\nstdout={}\nstderr={}",
            args.join(" "),
            output.status.code().unwrap_or(-1),
            text(&output.stdout),
            text(&output.stderr)
        );
        output
    }

    fn read_state(&self) -> Value {
        load_runtime_state(&self.workspace).expect("read runtime state")
    }

    fn tmux_log(&self) -> String {
        fs::read_to_string(self.workspace.join("tmux.log")).unwrap_or_default()
    }
}

#[derive(Debug)]
struct HealthRow {
    status: Option<String>,
    current_task_id: Option<String>,
}

fn base_state(workspace: &Path, endpoint: &str, worker: Value, receiver: Value) -> Value {
    json!({
        "active_team_key": TEAM,
        "team_key": TEAM,
        "session_name": TEAM_SESSION,
        "team_dir": workspace.to_string_lossy(),
        "tmux_endpoint": endpoint,
        "tmux_socket": endpoint,
        "tmux_socket_source": "seed",
        "agents": {
            WORKER: worker.clone()
        },
        "leader_receiver": receiver.clone(),
        "teams": {
            TEAM: {
                "active_team_key": TEAM,
                "team_key": TEAM,
                "session_name": TEAM_SESSION,
                "team_dir": workspace.to_string_lossy(),
                "tmux_endpoint": endpoint,
                "tmux_socket": endpoint,
                "tmux_socket_source": "seed",
                "agents": {
                    WORKER: worker
                },
                "leader_receiver": receiver
            }
        }
    })
}

fn stale_busy_worker(pid: u32) -> Value {
    let mut worker = running_worker(pid);
    worker["activity"] = json!({
        "status": "working",
        "confidence": 0.95,
        "rationale": "pre_restart_fixture"
    });
    worker["worker_state"] = json!("BUSY");
    worker["last_output_at"] = json!("2026-07-12T10:00:00Z");
    worker["last_output_hash"] = json!("old-output-hash");
    worker["current_turn_message_id"] = json!(OLD_MESSAGE_ID);
    worker["current_task_id"] = json!(OLD_MESSAGE_ID);
    worker["task_id"] = json!(OLD_MESSAGE_ID);
    worker["coordinator_idle_capture_next_at"] = json!("2026-07-12T10:01:00Z");
    worker["spawn_epoch"] = json!(1);
    worker
}

fn running_worker(pid: u32) -> Value {
    json!({
        "id": WORKER,
        "name": WORKER,
        "provider": "fake",
        "model": "fake",
        "window": WORKER,
        "status": "running",
        "worker_state": "PROBABLY_IDLE",
        "pane_pid": pid,
        "pid": pid,
        "process_started": true,
        "spawned_at": "2026-07-12T10:00:00Z",
        "spawn_cwd": ""
    })
}

/// A real PID that belonged to this test and has already exited and been reaped.
fn reaped_child_pid() -> u32 {
    let mut child = Command::new("/usr/bin/true")
        .spawn()
        .expect("spawn short-lived carrier");
    let pid = child.id();
    child.wait().expect("reap short-lived carrier");
    pid
}

fn assert_ready_is_not_idle(
    worker: &Value,
    health: Option<&HealthRow>,
    context: &str,
    state: &Value,
) {
    assert_ne!(
        worker.pointer("/activity/status").and_then(Value::as_str),
        Some("idle"),
        "{context}; worker={worker}; health={health:?}; state={state}"
    );
    assert_ne!(
        worker
            .pointer("/activity/rationale")
            .and_then(Value::as_str),
        Some("idle_prompt"),
        "{context}; worker={worker}; health={health:?}; state={state}"
    );
    assert_ne!(
        worker.get("worker_state").and_then(Value::as_str),
        Some("PROBABLY_IDLE"),
        "{context}; worker={worker}; health={health:?}; state={state}"
    );
    assert_ne!(
        health.and_then(|row| row.status.as_deref()),
        Some("IDLE"),
        "{context}; worker={worker}; health={health:?}; state={state}"
    );

    if let Some(status) = worker.pointer("/activity/status").and_then(Value::as_str) {
        assert_eq!(
            status, "uncertain",
            "{context}: fake READY may write uncertain or no activity, but not a decisive state; worker={worker}; health={health:?}; state={state}"
        );
    }
    if let Some(worker_state) = worker.get("worker_state").and_then(Value::as_str) {
        assert_eq!(
            worker_state, "UNKNOWN",
            "{context}: fake READY may write UNKNOWN or no worker_state, but not idle/busy; worker={worker}; health={health:?}; state={state}"
        );
    }
    if let Some(status) = health.and_then(|row| row.status.as_deref()) {
        assert_eq!(
            status, "UNKNOWN",
            "{context}: fake READY may write UNKNOWN or no agent_health row, but not idle/busy; worker={worker}; health={health:?}; state={state}"
        );
    }
}

fn role_doc() -> String {
    format!(
        "---\nname: {WORKER}\nrole: Fake helper\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nFake helper.\n"
    )
}

fn cli_binary_path() -> String {
    fs::canonicalize(env!("CARGO_BIN_EXE_team-agent"))
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_team-agent")))
        .to_string_lossy()
        .to_string()
}

fn json_output(output: &Output, label: &str) -> Value {
    let stdout = text(&output.stdout);
    let start = stdout.find('{').unwrap_or_else(|| {
        panic!(
            "{label}: stdout must contain JSON object; code={:?} stdout={stdout:?} stderr={:?}",
            output.status.code(),
            text(&output.stderr)
        )
    });
    let end = stdout.rfind('}').expect("stdout JSON object end");
    serde_json::from_str(&stdout[start..=end]).unwrap_or_else(|error| {
        panic!(
            "{label}: parse JSON failed: {error}; stdout={stdout:?} stderr={:?}",
            text(&output.stderr)
        )
    })
}

fn output_text(output: &Output) -> String {
    format!(
        "code={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}
