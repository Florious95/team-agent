//! 0.5.31 RED contract: follow-up locks for reboot tmux recovery.
//!
//! References:
//! - `.team/artifacts/0529-casea-restart-converge-triage.md` §6.1-§6.3.
//! - Gate evidence: 0.5.29 Case A physical rerun and Case C human status gap.
//!
//! User-visible contract:
//! - Claim uses the current caller tmux endpoint as an observed candidate, not
//!   a fallback.
//! - Fake/no-spawn restart bypasses are test-only and must not look physical.
//! - Human status renders the same restart hint JSON status already exposes.
//! - Restart after endpoint convergence creates the team on the selected socket.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use serial_test::serial;
use team_agent::state::persist::{load_runtime_state, save_runtime_state};

const TEAM: &str = "current";
const WORKER: &str = "worker";
const TEAM_SESSION: &str = "team-0531-current";

#[test]
#[serial(env)]
fn claim_uses_current_tmux_endpoint_as_observed_candidate() {
    let case = Recovery0531Case::new("r1-observed-caller");
    case.seed_stale_old_endpoint_state("fake");
    case.write_team_spec("fake", "fake");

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
    let claim_json = json_output(&claim, "R1 claim-leader");
    let state = case.read_state();
    let observed = case.new_socket();

    assert_eq!(
        claim_json
            .pointer("/topology_convergence/new_tmux_endpoint")
            .and_then(Value::as_str),
        Some(observed),
        "R1: claim must converge to the current $TMUX endpoint that actually hosts the caller pane; json={claim_json} state={state} tmux_log={}",
        case.tmux_log()
    );
    assert_eq!(
        claim_json
            .pointer("/topology_convergence/candidate_source")
            .and_then(Value::as_str),
        Some("observed_target_endpoint"),
        "R1: current $TMUX endpoint that actually lists the caller pane must be a first-class observed_target_endpoint, not fallback_tmux_env; json={claim_json} tmux_log={}",
        case.tmux_log()
    );
    assert_eq!(
        state.pointer("/tmux_endpoint").and_then(Value::as_str),
        Some(observed),
        "R1: root tmux_endpoint must persist the observed caller endpoint; state={state}"
    );
    assert_eq!(
        state
            .pointer("/teams/current/leader_receiver/tmux_socket")
            .and_then(Value::as_str),
        Some(observed),
        "R1: canonical nested leader_receiver must persist the observed caller endpoint; state={state}"
    );
    assert!(
        state.pointer("/leader_receiver").is_none(),
        "R1 guard: Stage3 canonical-only save must not reintroduce raw root leader_receiver; state={state}"
    );
}

#[test]
#[serial(env)]
fn fake_no_spawn_restart_bypass_requires_explicit_test_gate() {
    let case = Recovery0531Case::new("r2-fake-bypass").without_test_env_for_child();
    case.create_team_session();
    case.seed_converged_state("fake");
    case.write_team_spec("fake", "fake");
    case.seed_healthy_coordinator();

    let restart = case.run_ta(&["restart", case.workspace_str(), "--team", TEAM, "--json"]);
    let events = restart_spawn_events(&case);
    assert!(
        events.iter().any(|event| event["agent_id"] == WORKER),
        "R2: the production-like restart must reach the worker spawn, not a caller refusal; restart={}; events={events:?}", output_text(&restart)
    );
    let fake_events = events
        .iter()
        .filter(|event| {
            event.get("tmux_start_mode").and_then(Value::as_str) == Some("fake_harness")
                || event
                    .get("argv")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
        })
        .collect::<Vec<_>>();

    assert!(
        fake_events.is_empty(),
        "R2: production-like restart with convergence marker + fake provider must not silently take fake no-spawn bypass without an explicit test-only gate; restart={}; fake_events={fake_events:?}; state={}; tmux_log={}",
        output_text(&restart),
        case.read_state(),
        case.tmux_log()
    );
    let state = case.read_state();
    assert!(
        !agent_pane_id(&state).is_some_and(|pane| pane.starts_with("__team_agent_fake_harness_")),
        "R2: readiness must not record a harness sentinel as a physical addressable worker pane in production-like env; state={state}; restart={}",
        output_text(&restart)
    );
}

#[test]
#[serial(env)]
fn human_status_detail_renders_session_missing_restart_hint() {
    let case = Recovery0531Case::new("r3-human-status-hint");
    case.seed_stale_old_endpoint_state("fake");
    case.write_team_spec("fake", "fake");

    let before = team_agent::state::projection::select_runtime_state(&case.workspace, Some(TEAM))
        .expect("R3 selected state before status");
    assert_terminal_worker_registration(&before, "R3 before status");

    let status = case.run_ta(&[
        "status",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--detail",
        "--json",
    ]);
    let status_json = json_output(&status, "R3 brief status");
    let node = status_json
        .get("nodes")
        .and_then(Value::as_array)
        .and_then(|nodes| {
            nodes
                .iter()
                .find(|node| node.get("name").and_then(Value::as_str) == Some(WORKER))
        })
        .expect("R3 brief status worker");
    assert_eq!(
        node.get("runtime_status").and_then(Value::as_str),
        Some("stopped"),
        "R3: missing tmux session with canonical terminal registration must remain stopped; node={node}"
    );
    let after = team_agent::state::projection::select_runtime_state(&case.workspace, Some(TEAM))
        .expect("R3 selected state after status");
    assert_terminal_worker_registration(&after, "R3 after status");
    let diagnose = case.run_ta(&[
        "doctor",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--json",
    ]);
    let diagnose_json = json_output(&diagnose, "R3 diagnose");
    // 262f6cdb (doctor v1) retired the tmux_session_missing issue id. The
    // terminal (stopped) worker is not a live seat, so L3 never reports it as
    // a seat fault (consistent with status=stopped), and doctor still names one
    // executable, team-scoped repair for the unhealthy team.
    let links = diagnose_json["links"].as_array().expect("doctor v1 links");
    let seats = links.iter().find(|link| link["id"] == "L3").expect("L3");
    assert_ne!(
        seats["status"], "FAIL",
        "R3: a stopped worker is not a seat fault; diagnose={diagnose_json}"
    );
    let argv = diagnose_json["next_action"]["argv"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        diagnose_json["ok"] == false
            && argv.first().is_some_and(|arg| arg == "team-agent")
            && argv.iter().any(|arg| arg == "restart" || arg == "claim-leader")
            && argv.windows(2).any(|pair| pair[0] == "--team" && pair[1] == TEAM),
        "R3: diagnose must carry an executable team-scoped repair; diagnose={diagnose_json}; tmux_log={}",
        case.tmux_log()
    );
}

#[test]
#[serial(env)]
fn restart_after_convergence_uses_physical_spawn_on_selected_endpoint() {
    // A real-CLI legacy worker (Copilot), not the fake provider: the physical
    // spawn path must be exercised, never the fake no-spawn harness.
    let case = Recovery0531Case::new("r4-physical-spawn");
    case.install_copilot();
    case.seed_converged_state("copilot");
    case.write_team_spec("copilot", "gpt-5");
    case.seed_healthy_coordinator();

    let restart = case.run_ta(&["restart", case.workspace_str(), "--team", TEAM, "--json"]);
    let restart_json = json_output(&restart, "R4 restart");
    let events = restart_spawn_events(&case);
    let spawn_event = events
        .iter()
        .find(|event| event.get("agent_id").and_then(Value::as_str) == Some(WORKER))
        .unwrap_or_else(|| {
            panic!(
                "R4: missing provider.worker.spawn_argv for {WORKER}; events={events:?}; output={}",
                output_text(&restart)
            )
        });

    // 95cb2f3d/e0652b62: a worker restart that succeeds while the leader
    // binding is still unverified reports restarted_binding_pending (ok:true)
    // with a claim-leader next action; physical spawn assertions are unchanged.
    let status = restart_json.get("status").and_then(Value::as_str);
    assert!(
        matches!(status, Some("restarted" | "restarted_binding_pending")) && restart_json["ok"] == true,
        "R4 setup: restart must complete before physical endpoint assertions; output={}; tmux_log={}",
        output_text(&restart),
        case.tmux_log()
    );
    if status == Some("restarted_binding_pending") {
        assert!(
            restart_json["next_actions"].as_array().is_some_and(|actions| actions.iter()
                .any(|action| action.as_str().is_some_and(|text| text.starts_with("team-agent claim-leader")))),
            "R4: a pending leader binding must name its claim-leader next action; output={restart_json}"
        );
    }
    assert!(
        !spawn_event
            .get("argv")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty),
        "R4: physical restart spawn event must carry non-empty provider argv; event={spawn_event}; events={events:?}"
    );
    assert_ne!(
        spawn_event.get("tmux_start_mode").and_then(Value::as_str),
        Some("fake_harness"),
        "R4: physical restart must not regress to fake_harness mode; event={spawn_event}"
    );
    assert_eq!(
        spawn_event.get("tmux_endpoint").and_then(Value::as_str),
        Some(case.new_socket()),
        "R4: spawn metadata must name the selected converged endpoint; event={spawn_event}"
    );
    assert!(
        case.tmux_log()
            .lines()
            .any(|line| line.starts_with(&format!("{}\t", case.new_socket()))
                && line.contains(" new-session ")
                && line.contains(TEAM_SESSION)),
        "R4: restart must physically create the team session on the new selected socket; tmux_log={}",
        case.tmux_log()
    );
    assert!(
        !case
            .tmux_log()
            .lines()
            .any(|line| line.starts_with(&format!("{}\t", case.old_socket))
                && (line.contains(" new-session ") || line.contains(" new-window "))
                && line.contains(TEAM_SESSION)),
        "R4: restart must not create the team session on the stale old socket; tmux_log={}",
        case.tmux_log()
    );
    assert_attach_commands_use_new_endpoint(&restart_json, &case);
}

struct Recovery0531Case {
    coordinator: hermetic_guard::proc_guard::FixtureGroup,
    env: hermetic_guard::HermeticTestEnv,
    workspace: PathBuf,
    fake_bin: PathBuf,
    old_socket: String,
    receiver: Value,
    inherit_test_env: bool,
}

impl Recovery0531Case {
    fn new(tag: &str) -> Self {
        let env = hermetic_guard::HermeticTestEnv::for_subprocess_with_leader(tag);
        let workspace = env.root().to_path_buf();
        fs::create_dir_all(workspace.join(".team/runtime")).expect("create runtime dir");
        let fake_bin = workspace.join("fake-bin");
        fs::create_dir_all(&fake_bin).expect("create fake-bin dir");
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
        let case = Self {
            coordinator: hermetic_guard::spawn_owned_coordinator(&workspace),
            old_socket: hermetic_guard::short_tmux_socket(tag)
                .to_str()
                .unwrap()
                .to_owned(),
            env,
            workspace,
            fake_bin,
            receiver,
            inherit_test_env: true,
        };
        case.trace_tmux();
        case
    }

    fn create_team_session(&self) {
        let mut tmux = Command::new(hermetic_guard::fixture_tmux_binary());
        self.env.configure_command(&mut tmux);
        let out = tmux
            .args([
                "new-session",
                "-d",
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
    }

    fn install_copilot(&self) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.fake_bin.join("copilot");
        fs::write(
            &path,
            format!(
                r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "1.0.0"; exit 0; fi
printf '%s\n' '{}'
exec sleep 90
"#,
                shell_single_quoted_payload(team_agent::provider::COPILOT_READY_MARKER)
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn without_test_env_for_child(mut self) -> Self {
        self.inherit_test_env = false;
        self
    }

    fn workspace_str(&self) -> &str {
        self.workspace.to_str().expect("workspace path is utf8")
    }

    fn new_socket(&self) -> &str {
        self.receiver["tmux_socket"].as_str().unwrap()
    }

    fn seed_stale_old_endpoint_state(&self, provider: &str) {
        self.seed_state(provider, &self.old_socket, None);
    }

    fn seed_converged_state(&self, provider: &str) {
        self.seed_state(
            provider,
            self.new_socket(),
            Some(json!({
                "status": "converged",
                "reason": "old_team_session_absent_on_live_endpoint",
                "old_tmux_endpoint": self.old_socket,
                "new_tmux_endpoint": self.new_socket(),
                "candidate_source": "observed_target_endpoint",
                "persisted": true
            })),
        );
    }

    fn seed_state(&self, provider: &str, endpoint: &str, convergence: Option<Value>) {
        let worker = json!({
            "id": WORKER,
            "name": WORKER,
            "provider": provider,
            "model": if provider == "fake" { "fake" } else { "gpt-5" },
            "window": WORKER,
            // Converged positive recovery is crashed; R3 stays terminal stopped.
            "status": if convergence.is_some() { "dead" } else { "stopped" },
            "explicit_stop": false,
            "worker_state": "DEAD",
            "pane_id": "",
            "process_started": false
        });
        let mut receiver = self.receiver.clone();
        if convergence.is_none() {
            let mut former = Command::new("true").spawn().unwrap();
            receiver["pane_pid"] = json!(former.id());
            former.wait().unwrap();
            receiver
                .as_object_mut()
                .unwrap()
                .remove("pane_birth_identity");
            receiver["tmux_socket"] = json!(endpoint);
        }
        let mut state = json!({
            "active_team_key": TEAM,
            "team_key": TEAM,
            "session_name": TEAM_SESSION,
            "team_dir": self.workspace_str(),
            "tmux_endpoint": endpoint,
            "tmux_socket": endpoint,
            "tmux_socket_source": "seed",
            "agents": {
                WORKER: worker.clone()
            },
            "teams": {
                TEAM: {
                    "active_team_key": TEAM,
                    "team_key": TEAM,
                    "session_name": TEAM_SESSION,
                    "team_dir": self.workspace_str(),
                    "tmux_endpoint": endpoint,
                    "tmux_socket": endpoint,
                    "tmux_socket_source": "seed",
                    "agents": {
                        WORKER: worker
                    },
                    "leader_receiver": receiver.clone()
                }
            }
        });
        if let Some(convergence) = convergence {
            state["topology_convergence"] = convergence.clone();
            state["teams"][TEAM]["topology_convergence"] = convergence;
        }
        save_runtime_state(&self.workspace, &state).expect("seed runtime state");
    }

    fn write_team_spec(&self, provider: &str, model: &str) {
        fs::write(
            self.workspace.join("TEAM.md"),
            format!(
                "---\nname: {team}\nobjective: 0.5.31 reboot recovery follow-up contract.\nprovider: {provider}\ndisplay_backend: none\n---\n\nTeam.\n",
                team = TEAM,
                provider = provider
            ),
        )
        .expect("write source TEAM.md");
        let agents_dir = self.workspace.join("agents");
        fs::create_dir_all(&agents_dir).expect("create source agents dir");
        fs::write(
            agents_dir.join(format!("{WORKER}.md")),
            role_doc(WORKER, provider, model),
        )
        .expect("write source worker role");

        let spec = format!(
            r#"version: 1
team:
  name: "{team}"
  mode: "supervisor_worker"
  objective: "0.5.31 reboot recovery follow-up contract"
  workspace: "{workspace}"
leader:
  id: "leader"
  role: "leader"
  provider: "codex"
  model: null
  tools: []
agents:
  - id: "{worker}"
    role: "worker"
    provider: "{provider}"
    model: "{model}"
    auth_mode: "subscription"
    working_directory: "{workspace}"
    system_prompt:
      inline: "worker"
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
            provider = provider,
            model = model,
            session = TEAM_SESSION
        );
        fs::write(self.workspace.join("team.spec.yaml"), &spec).expect("write root spec");
        let runtime_spec_dir = self.workspace.join(".team/runtime").join(TEAM);
        fs::create_dir_all(&runtime_spec_dir).expect("create runtime spec dir");
        fs::write(runtime_spec_dir.join("team.spec.yaml"), spec).expect("write runtime spec");
    }

    fn seed_healthy_coordinator(&self) {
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
        let pid = team_agent::coordinator::Pid::new(self.coordinator.id());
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
        if !self.inherit_test_env {
            for key in [
                "TEAM_AGENT_TEST_TMP",
                "TEAM_AGENT_KEEP_TEST_TMP",
                "TEAM_AGENT_TEST_ENDPOINT_CONVERGENCE_HARNESS_SPEC_FALLBACK",
            ] {
                command.env_remove(key);
            }
        }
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

    fn trace_tmux(&self) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.fake_bin.join("tmux");
        fs::write(
            &path,
            format!(
                r#"#!/bin/sh
endpoint=default
previous=""
for arg in "$@"; do
  if [ "$previous" = "-S" ] || [ "$previous" = "-L" ]; then
    endpoint="$arg"
    break
  fi
  previous="$arg"
done
printf '%s\t%s\n' "$endpoint" "$*" >> '{}'
exec '{}' "$@"
"#,
                shell_single_quoted_payload(&self.tmux_log_path().to_string_lossy()),
                hermetic_guard::fixture_tmux_binary().display()
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read_state(&self) -> Value {
        load_runtime_state(&self.workspace).expect("read runtime state")
    }

    fn tmux_log_path(&self) -> PathBuf {
        self.workspace.join("fake-tmux.log")
    }

    fn tmux_log(&self) -> String {
        fs::read_to_string(self.tmux_log_path()).unwrap_or_default()
    }
}

fn assert_terminal_worker_registration(state: &Value, label: &str) {
    let worker = state
        .pointer("/agents/worker")
        .unwrap_or_else(|| panic!("{label}: canonical worker registration missing; state={state}"));
    assert_eq!(
        worker.get("status").and_then(Value::as_str),
        Some("stopped"),
        "{label}: selected canonical worker must be terminal stopped; worker={worker}"
    );
    assert_eq!(
        worker.get("worker_state").and_then(Value::as_str),
        Some("DEAD"),
        "{label}: selected canonical worker must retain DEAD registration; worker={worker}"
    );
    assert_eq!(
        worker.get("process_started").and_then(Value::as_bool),
        Some(false),
        "{label}: selected canonical worker must retain process_started=false; worker={worker}"
    );
}

fn role_doc(id: &str, provider: &str, model: &str) -> String {
    format!(
        "---\nname: {id}\nrole: Worker {id}\nprovider: {provider}\nmodel: {model}\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nWorker {id}.\n"
    )
}

fn cli_binary_path() -> String {
    fs::canonicalize(env!("CARGO_BIN_EXE_team-agent"))
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_team-agent")))
        .to_string_lossy()
        .to_string()
}

fn restart_spawn_events(case: &Recovery0531Case) -> Vec<Value> {
    events(&case.workspace)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event.get("event").and_then(Value::as_str) == Some("provider.worker.spawn_argv")
                && event.get("source").and_then(Value::as_str) == Some("restart")
        })
        .collect()
}

fn assert_attach_commands_use_new_endpoint(value: &Value, case: &Recovery0531Case) {
    let commands = value
        .get("attach_commands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert!(
        commands.iter().any(|command| command.contains(case.new_socket())),
        "R4: attach_commands must point at the converged new endpoint; commands={commands:?}; json={value}"
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.contains(&case.old_socket)),
        "R4: attach_commands must not point at {}; commands={commands:?}; json={value}",
        case.old_socket
    );
}

fn agent_pane_id(state: &Value) -> Option<&str> {
    state
        .pointer("/agents/worker/pane_id")
        .and_then(Value::as_str)
        .or_else(|| {
            state
                .pointer("/teams/current/agents/worker/pane_id")
                .and_then(Value::as_str)
        })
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

fn events(workspace: &Path) -> String {
    fs::read_to_string(workspace.join(".team/logs/events.jsonl")).unwrap_or_default()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

fn shell_single_quoted_payload(text: &str) -> String {
    text.replace('\'', "'\\''")
}
