//! Sixth-case RED contract: legacy bare worker pane records must not deadlock
//! explicit leader recovery.
//!
//! References:
//! - `.team/artifacts/legacy-bare-pane-claim-deadlock-locate.md` §8 RED 1/2
//!   and §10 deadlock exit principle.
//! - `.team/artifacts/claim-endpoint-nonconvergence-locate.md` §10 RED 5:
//!   repair next-actions must be restart-after-action exits.
//!
//! User-visible contract:
//! - A stale legacy worker row that only matches the caller by bare `%pane_id`
//!   must not make `claim-leader`/`takeover` refuse `caller_not_leader_shaped`.
//! - A truly live worker tuple must still be refused, so the anti-self-promotion
//!   guard is preserved.
//! - `refused_dirty_topology.next_actions` must point to executable commands
//!   that do not route the operator back into the same stale bare-pane refusal.
//! - In an old-endpoint-dead fixture, repair next-actions must also converge
//!   endpoint state so the next `restart` succeeds instead of repeating the
//!   same dirty-topology refusal.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use serial_test::serial;

const TEAM: &str = "current";
const WORKER: &str = "fetcher";
const TEAM_SESSION: &str = "team-video-workflow";

#[test]
#[serial(env)]
fn red1_stale_legacy_bare_worker_pane_must_not_block_claim_leader() {
    let case = LegacyPaneCase::new("red1-stale-claim", PaneShape::StaleLegacyWorker);
    let output = case.run_ta(&[
        "claim-leader",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--confirm",
        "--json",
    ]);
    let value = json_output(&output, "RED1 claim-leader stale legacy worker");
    assert_not_caller_not_leader_shaped(
        &case.workspace,
        &output,
        &value,
        "RED1: stale legacy worker matching the caller's pane ID with dead pane_pid and no tuple proof must not block claim-leader; the lease guard must use endpoint/session/window/pane/pid tuple evidence, not bare pane_id",
    );
    assert!(
        output.status.success() && value.get("ok").and_then(Value::as_bool) == Some(true),
        "RED1: claim-leader should be executable recovery under the stale legacy bare-pane fixture; expected ok=true/claimed or already_bound, got code={:?} value={value} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[serial(env)]
fn red2_live_worker_tuple_still_refuses_self_promotion() {
    let case = LegacyPaneCase::new("red2-live-worker", PaneShape::LiveWorkerTuple);
    let output = case.run_ta(&[
        "claim-leader",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--confirm",
        "--json",
    ]);
    let value = json_output(&output, "RED2 live worker tuple claim-leader");
    assert_eq!(
        value.get("status").and_then(Value::as_str),
        Some("refused"),
        "RED2: a caller that is the live worker tuple must still be refused, not silently promoted; value={value}"
    );
    assert_eq!(
        value.get("reason").and_then(Value::as_str),
        Some("caller_not_leader_shaped"),
        "RED2: anti-self-promotion guard must remain for endpoint/session/window/pane/pid validated workers; value={value}"
    );
    // c28a675f added the earlier endpoint-qualified worker gate, whose copy
    // names the worker and redirects to the actual leader pane.
    assert!(
        value
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| action.contains("not a worker pane")
                || action.contains(&format!(
                    "registered as active worker {WORKER}; use the actual leader pane"
                ))),
        "RED2: refusal must tell the operator not to claim from a worker pane; value={value}"
    );
}

#[test]
#[serial(env)]
fn red3_refused_dirty_topology_next_actions_are_executable_deadlock_exits() {
    let case = LegacyPaneCase::new("red3-next-actions", PaneShape::StaleLegacyWorker);
    let restart = case.run_ta(&["restart", case.workspace_str(), "--team", TEAM, "--json"]);
    let restart_json = json_output(&restart, "RED3 restart dirty topology");
    assert_eq!(
        restart_json.get("status").and_then(Value::as_str),
        Some("refused_dirty_topology"),
        "RED3 setup: restart must fail closed on the socket split fixture before validating next_actions; value={restart_json}"
    );
    let actions = restart_json
        .get("next_actions")
        .and_then(Value::as_array)
        .unwrap_or_else(|| {
            panic!(
                "RED3: refused_dirty_topology must expose executable next_actions; value={restart_json}"
            )
        });
    assert!(
        !actions.is_empty(),
        "RED3: refused_dirty_topology must not leave the operator without a recovery command; value={restart_json}"
    );
    assert!(
        actions.iter().any(|action| {
            action.as_str().is_some_and(|text| {
                text.contains("team-agent doctor") || text.contains("restart") || contains_rebind_command(text)
            })
        }),
        "RED3: next_actions must include an applicable diagnose/restart/rebind command for the socket split; actions={actions:?}"
    );
    assert!(
        actions.iter().any(|action| {
            action
                .as_str()
                .is_some_and(|text| text.contains("socket") || text.contains("endpoint"))
        }),
        "RED3: next_actions must name the socket/endpoint split being protected; actions={actions:?}"
    );

    let executable = actions
        .iter()
        .filter_map(|action| action.as_str().and_then(executable_team_agent_argv))
        .count();
    assert!(
        executable >= 1,
        "RED3: at least one next_action must be an executable team-agent command; actions={actions:?}"
    );
    for action in actions {
        let text = action.as_str().unwrap_or_else(|| {
            panic!("RED3: next_actions entries must be strings; action={action}")
        });
        if executable_team_agent_argv(text).is_none() {
            assert!(
                text.contains("socket") || text.contains("endpoint") || text.contains("tmux"),
                "RED3: non-command next_actions must still name the topology repair; action={text}"
            );
            continue;
        }
        let argv = executable_team_agent_argv(text).unwrap_or_else(|| {
            panic!(
                "RED3: every refused_dirty_topology next_action must be an executable `team-agent ...` command under the same dirty fixture; got {text:?}"
            )
        });
        let output = case.run_ta_vec(&argv);
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !combined.contains("caller_not_leader_shaped"),
            "RED3: next_action `{text}` executed under the same dirty/stale fixture must not deadlock by returning caller_not_leader_shaped again; code={:?} output={combined}",
            output.status.code()
        );
        if contains_rebind_command(text) {
            let restart_after_action =
                case.run_ta(&["restart", case.workspace_str(), "--team", TEAM, "--json"]);
            let restart_after_json = json_output(
                &restart_after_action,
                "RED3 restart after repair next_action",
            );
            assert_eq!(
                restart_after_json.get("status").and_then(Value::as_str),
                Some("restarted"),
                "RED3/RED5: repair next_action `{text}` must be a true deadlock exit in the old-endpoint-dead fixture; after it succeeds, restart must not repeat the same tmux_endpoint_socket_conflict/leader_receiver_socket_mismatch loop. code={:?} json={restart_after_json} stdout={} stderr={}",
                restart_after_action.status.code(),
                String::from_utf8_lossy(&restart_after_action.stdout),
                String::from_utf8_lossy(&restart_after_action.stderr)
            );
            assert_no_dirty_topology_issue(
                &restart_after_json,
                "tmux_endpoint_socket_conflict",
                "RED3/RED5: restart after repair next_action must not repeat tmux_endpoint_socket_conflict",
            );
            assert_no_dirty_topology_issue(
                &restart_after_json,
                "leader_receiver_socket_mismatch",
                "RED3/RED5: restart after repair next_action must not repeat leader_receiver_socket_mismatch",
            );
        }
    }
}

/// `takeover` is retired; the stale-legacy-worker fix is inherited only through
/// `claim-leader --confirm` (case above). The retired verb must refuse with exactly that
/// next step and leave the stale fixture untouched. It used to assert only that one
/// refusal reason was absent, which every refusal of a retired verb satisfies.
#[test]
#[serial(env)]
fn red1_takeover_inherits_stale_legacy_bare_worker_fix() {
    let case = LegacyPaneCase::new("red1-stale-takeover", PaneShape::StaleLegacyWorker);
    let before = tree_bytes(&case.workspace.join(".team"));
    assert!(
        !before.is_empty(),
        "FIXTURE: the stale legacy worker state must exist"
    );
    let output = case.run_ta(&[
        "takeover",
        "--workspace",
        case.workspace_str(),
        "--team",
        TEAM,
        "--confirm",
        "--json",
    ]);
    let value = json_output(&output, "RED1 takeover stale legacy worker");
    assert_eq!(
        output.status.code(),
        Some(2),
        "RED1/takeover: the retired takeover verb must be a usage refusal (exit 2); value={value}"
    );
    assert_eq!(
        value.get("ok"),
        Some(&Value::Bool(false)),
        "RED1/takeover: value={value}"
    );
    let error = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        error.contains("takeover is retired")
            && error.contains("claim-leader")
            && error.contains("--confirm"),
        "RED1/takeover: the refusal must name the retired verb and its replacement `claim-leader --confirm`; value={value}"
    );
    assert!(
        tree_bytes(&case.workspace.join(".team")) == before,
        "RED1/takeover: a refused retired verb must leave the stale fixture's .team tree byte-identical"
    );
    assert_not_caller_not_leader_shaped(
        &case.workspace,
        &output,
        &value,
        "RED1/takeover: a retired-verb refusal must not reach the claim lease path",
    );
}

fn tree_bytes(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                files.insert(path, bytes);
            }
        }
    }
    files
}

fn assert_not_caller_not_leader_shaped(
    workspace: &Path,
    output: &Output,
    value: &Value,
    message: &str,
) {
    assert_ne!(
        value.get("reason").and_then(Value::as_str),
        Some("caller_not_leader_shaped"),
        "{message}; value={value}; stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !events(workspace).contains("caller_not_leader_shaped"),
        "{message}; event log must not emit caller_not_leader_shaped for stale legacy worker matches; value={value}"
    );
}

fn contains_rebind_command(text: &str) -> bool {
    ["claim-leader", "takeover", "attach-leader"]
        .iter()
        .any(|needle| text.split_whitespace().any(|token| token == *needle))
}

fn executable_team_agent_argv(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    let command = trimmed.strip_prefix("team-agent ")?;
    if command.contains(';') || command.contains('|') || command.contains("&&") {
        return None;
    }
    Some(command.split_whitespace().map(str::to_string).collect())
}

fn assert_no_dirty_topology_issue(value: &Value, issue_id: &str, message: &str) {
    let ids = value
        .get("issues")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|issue| {
            issue
                .as_str()
                .map(str::to_string)
                .or_else(|| issue.get("id").and_then(Value::as_str).map(str::to_string))
        })
        .collect::<Vec<_>>();
    assert!(
        !ids.iter().any(|id| id == issue_id),
        "{message}; issues={ids:?}; json={value}"
    );
}

#[derive(Clone, Copy)]
enum PaneShape {
    StaleLegacyWorker,
    LiveWorkerTuple,
}

struct LegacyPaneCase {
    workspace: PathBuf,
    env: hermetic_guard::HermeticTestEnv,
}

impl LegacyPaneCase {
    fn new(tag: &str, shape: PaneShape) -> Self {
        let env = hermetic_guard::HermeticTestEnv::for_subprocess_with_leader(tag);
        let workspace = env.root().to_path_buf();
        if matches!(shape, PaneShape::LiveWorkerTuple) {
            let mut tmux = Command::new(hermetic_guard::fixture_tmux_binary());
            env.configure_command(&mut tmux);
            let out = tmux
                .args(["rename-session", TEAM_SESSION, ";", "rename-window", WORKER])
                .output()
                .expect("name live worker");
            assert!(out.status.success(), "{out:?}");
        }
        seed_dirty_state(&env, shape);
        write_minimal_team_spec(&workspace);
        Self { workspace, env }
    }

    fn workspace_str(&self) -> &str {
        self.workspace
            .to_str()
            .expect("workspace path must be utf8")
    }

    fn run_ta(&self, args: &[&str]) -> Output {
        self.env.run_cli(&self.workspace, args)
    }

    fn run_ta_vec(&self, args: &[String]) -> Output {
        self.run_ta(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }
}

fn seed_dirty_state(env: &hermetic_guard::HermeticTestEnv, shape: PaneShape) {
    let workspace = env.root();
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
    let birth =
        team_agent_contract::host::process::process_birth_identity(pid).expect("live carrier");
    let stale_socket = hermetic_guard::short_tmux_socket("legacy-dead");
    let stale_socket = stale_socket.to_str().expect("dead endpoint");
    let mut child = Command::new("true").spawn().expect("short-lived carrier");
    let expired = child.id();
    child.wait().expect("reap expired carrier");
    let (worker_socket, pane_pid, status, leader_socket, leader_pid) = match shape {
        PaneShape::StaleLegacyWorker => (stale_socket, expired, "stopped", socket, pid),
        PaneShape::LiveWorkerTuple => {
            assert_eq!((session, window), (TEAM_SESSION, WORKER));
            (socket, pid, "running", stale_socket, expired)
        }
    };
    let mut worker = json!({
        "id": WORKER,
        "name": WORKER,
        "provider": "fake",
        "window": WORKER,
        "pane_id": pane,
        "pane_pid": pane_pid,
        "status": status
    });
    let mut receiver = json!({
        "mode": "direct_tmux",
        "status": "attached",
        "provider": "codex",
        "pane_id": pane,
        "pane_pid": leader_pid,
        "session_name": session,
        "window_name": window,
        "tmux_socket": leader_socket,
        "leader_session_uuid": "legacy-deadlock-leader",
        "owner_epoch": 7,
        "claimed_via": "claim-leader"
    });
    let mut owner = json!({
        "pane_id": pane,
        "provider": "codex",
        "pane_pid": leader_pid,
        "tmux_socket": leader_socket,
        "leader_session_uuid": "legacy-deadlock-leader",
        "machine_fingerprint": "machine-deadlock-red",
        "owner_epoch": 7,
        "claimed_via": "claim-leader"
    });
    match shape {
        PaneShape::StaleLegacyWorker => {
            receiver["pane_birth_identity"] = json!(birth);
            owner["pane_birth_identity"] = json!(birth);
        }
        PaneShape::LiveWorkerTuple => worker["pane_birth_identity"] = json!(birth),
    }
    team_agent::state::persist::save_runtime_state(
        workspace,
        &json!({
            "active_team_key": TEAM,
            "session_name": TEAM_SESSION,
            "team_dir": workspace.to_string_lossy().to_string(),
            "tmux_endpoint": worker_socket,
            "tmux_socket": leader_socket,
            "agents": {
                WORKER: worker.clone()
            },
            "leader_receiver": receiver.clone(),
            "team_owner": owner.clone(),
            "teams": {
                TEAM: {
                    "session_name": TEAM_SESSION,
                    "team_dir": workspace.to_string_lossy().to_string(),
                    "tmux_endpoint": worker_socket,
                    "tmux_socket": leader_socket,
                    "agents": {
                        WORKER: worker
                    },
                    "leader_receiver": receiver,
                    "team_owner": owner
                }
            }
        }),
    )
    .expect("seed runtime state");
}

fn write_minimal_team_spec(workspace: &Path) {
    let spec = format!(
        r#"version: 1
team:
  name: "{team}"
  mode: "supervisor_worker"
  objective: "legacy bare pane claim deadlock contract"
  workspace: "{workspace}"
leader:
  id: "leader"
  role: "leader"
  provider: "codex"
  model: null
  tools: []
agents:
  - id: "{worker}"
    role: "fetcher"
    provider: "fake"
    model: "fake"
    auth_mode: "subscription"
    working_directory: "{workspace}"
    system_prompt:
      inline: "fake worker"
      file: null
    tools: []
    permission_mode: "restricted"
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
  dangerously_skip_permissions: false
  fast: false
  tick_interval_sec: 2
  push_min_interval_sec: 60
  stuck_timeout_sec: 300
context:
  state_file: "team_state.md"
  artifact_dir: ".team/artifacts"
  log_dir: ".team/logs"
  summarization:
    worker_full_logs: "retain_outside_leader_context"
    state_update: "after_each_result"
tasks: []
"#,
        team = TEAM,
        worker = WORKER,
        session = TEAM_SESSION,
        workspace = workspace.display()
    );
    std::fs::write(workspace.join("team.spec.yaml"), &spec).expect("write root team.spec.yaml");
    let runtime_spec_dir = workspace.join(".team/runtime").join(TEAM);
    std::fs::create_dir_all(&runtime_spec_dir).expect("create runtime spec dir");
    std::fs::write(runtime_spec_dir.join("team.spec.yaml"), spec)
        .expect("write runtime team.spec.yaml");
}

fn json_output(output: &Output, label: &str) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let start = stdout.find('{').unwrap_or_else(|| {
        panic!(
            "{label}: stdout must contain JSON object; code={:?} stdout={stdout:?} stderr={:?}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let end = stdout.rfind('}').expect("stdout JSON object end");
    serde_json::from_str(&stdout[start..=end]).unwrap_or_else(|error| {
        panic!(
            "{label}: parse JSON failed: {error}; stdout={stdout:?} stderr={:?}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn events(workspace: &Path) -> String {
    std::fs::read_to_string(workspace.join(".team/logs/events.jsonl")).unwrap_or_default()
}
