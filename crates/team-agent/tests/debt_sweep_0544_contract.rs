//! 0.5.44 debt-sweep B-car RED contracts.
//!
//! User-visible contracts:
//! - Bare claim/takeover uses the canonical target team, not stale caller env.
//! - Endpoint convergence remains distinct from physical team-session readiness.
//! - Wrapper-launched providers without safe provider-positive evidence stay
//!   unverifiable, not alive or dead.
//! - The minimum bang gate is an executable private-socket add-agent harness,
//!   not another prose-only declaration.
//! - This car adds no new visible Team Agent commands.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
use hermetic_guard::HermeticTestEnv;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use serial_test::serial;

const ACTIVE_TEAM: &str = "fleet";
const SIBLING_TEAM: &str = "current";
const WORKER: &str = "fetcher";
const STALE_OWNER_PANE: &str = "%9";
const STALE_OWNER_PID: u32 = 47_641;
#[path = "support/human_catalog.rs"]
mod human_catalog;
use human_catalog::HUMAN_COMMANDS as BASELINE_VISIBLE_COMMANDS;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_team-agent")
}

#[test]
#[serial(env)]
fn b1_bare_claim_uses_active_fleet_not_stale_caller_env_and_reports_session_absent() {
    let case = FleetClaimCase::new("bare-claim-active-fleet");
    let before_current = case.team_state(SIBLING_TEAM);

    let claim = case.run_ta(&[
        "claim-leader",
        "--workspace",
        case.workspace_str(),
        "--confirm",
        "--json",
        "--detail",
    ]);
    let claim_json = json_output(&claim, "B1 bare claim-leader");
    assert_binding_ok(&claim, &claim_json, "B1 bare claim-leader");

    assert_checked_paths_target(&claim_json, ACTIVE_TEAM, "B1 bare claim-leader");
    assert_team_session_ready(&claim_json, Some(false), "B1 bare claim-leader");
    assert_convergence_event_target_and_readiness(&case, "claim-leader", ACTIVE_TEAM, Some(false));
    assert_root_and_team_converged(&case.read_state(), &case.new_socket, ACTIVE_TEAM);
    assert_eq!(
        case.team_state(SIBLING_TEAM),
        before_current,
        "B1: bare claim must not mutate preserved sibling team `{SIBLING_TEAM}`"
    );
}

#[test]
#[serial(env)]
fn b1_bare_takeover_uses_active_fleet_not_stale_caller_env_and_reports_session_absent() {
    let case = FleetClaimCase::new("bare-takeover-active-fleet");
    let before_current = case.team_state(SIBLING_TEAM);

    // e0652b62 retired `takeover`: it is refused before any effect and names
    // its replacement, `claim-leader --confirm`, which keeps this contract.
    let before_state = case.read_state();
    let retired = case.run_ta(&[
        "takeover",
        "--workspace",
        case.workspace_str(),
        "--confirm",
        "--json",
    ]);
    let retired_json = json_output(&retired, "B1 retired bare takeover");
    assert!(
        !retired.status.success()
            && retired_json["error"]
                .as_str()
                .is_some_and(|error| error.contains("retired") && error.contains("claim-leader")),
        "B1: takeover must be a retired verb naming claim-leader; json={retired_json}"
    );
    assert_eq!(
        case.read_state(),
        before_state,
        "B1: the retired takeover verb must not mutate state"
    );

    let takeover = case.run_ta(&[
        "claim-leader",
        "--workspace",
        case.workspace_str(),
        "--confirm",
        "--json",
        "--detail",
    ]);
    let takeover_json = json_output(&takeover, "B1 bare claim-leader --confirm");
    assert_binding_ok(&takeover, &takeover_json, "B1 bare claim-leader --confirm");

    assert_checked_paths_target(
        &takeover_json,
        ACTIVE_TEAM,
        "B1 bare claim-leader --confirm",
    );
    assert_team_session_ready(
        &takeover_json,
        Some(false),
        "B1 bare claim-leader --confirm",
    );
    assert_convergence_event_target_and_readiness(&case, "claim-leader", ACTIVE_TEAM, Some(false));
    assert_root_and_team_converged(&case.read_state(), &case.new_socket, ACTIVE_TEAM);
    assert_eq!(
        case.team_state(SIBLING_TEAM),
        before_current,
        "B1: bare takeover must not mutate preserved sibling team `{SIBLING_TEAM}`"
    );
}

#[test]
#[serial(env)]
fn b1_explicit_current_still_targets_current_not_active_fleet() {
    let case = FleetClaimCase::new("explicit-current-stays-current");
    let before_fleet = case.team_state(ACTIVE_TEAM);

    let claim = case.run_ta(&[
        "claim-leader",
        "--workspace",
        case.workspace_str(),
        "--team",
        SIBLING_TEAM,
        "--confirm",
        "--json",
        "--detail",
    ]);
    let claim_json = json_output(&claim, "B1 explicit current claim-leader");
    assert_binding_ok(&claim, &claim_json, "B1 explicit current claim-leader");

    assert_checked_paths_target(&claim_json, SIBLING_TEAM, "B1 explicit current");
    assert_team_session_ready(&claim_json, Some(false), "B1 explicit current");
    assert_team_converged(&case.read_state(), &case.new_socket, SIBLING_TEAM);
    assert_eq!(
        case.team_state(ACTIVE_TEAM),
        before_fleet,
        "B1: explicit --team current must not be swallowed by active_team_key=fleet"
    );
}

#[test]
fn b_car_adds_no_new_visible_team_agent_commands() {
    let output = Command::new(bin())
        .arg("--help")
        .output()
        .expect("run team-agent --help");
    assert!(
        output.status.success(),
        "help must run before checking command count; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    let commands = visible_commands(&help);
    let actual_commands = commands.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let expected_commands = BASELINE_VISIBLE_COMMANDS
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    assert!(
        !actual_commands.contains("results"),
        "retired results must not enter Human help; visible commands={commands:?}"
    );
    assert_eq!(
        actual_commands, expected_commands,
        "B car governance: visible command set must equal Human29, not an open-ended superset; visible commands={commands:?}"
    );
    assert_eq!(
        commands.len(),
        expected_commands.len(),
        "B car governance: visible command list must equal the exact published set with no duplicates; visible commands={commands:?}"
    );
    for forbidden in [
        "repair-provider",
        "provider-diagnose",
        "bang-gate",
        "env-isolate",
    ] {
        assert!(
            !commands.iter().any(|command| command == forbidden),
            "B car must internalize fixes in existing paths, not add `{forbidden}`; commands={commands:?}"
        );
    }
}

#[test]
fn b4_minimum_bang_gate_is_promoted_from_declaration_to_executable_harness() {
    let candidates = candidate_gate_files();
    let required = [
        "TMUX_SERVER_DEATH_0544_BANG_ADD_AGENT_OUTCOMES",
        "#!",
        "--contract-check",
        "send-keys",
        "add-agent",
        "--role-file",
        "--workspace",
        "--team",
        "private",
        "PATH",
        "team-agent",
        "tmux",
        "success",
        "failure",
        "mcp.server_exit",
        "coordinator.session_missing",
    ];
    let matches = candidates
        .iter()
        .filter(|(path, text)| {
            path.starts_with("tools/gate-harness/")
                && !path.ends_with(".md")
                && required.iter().all(|needle| text.contains(needle))
        })
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let Some(path) = matches.first() else {
        panic!(
            "B4: 0.5.44 must promote the minimum bang/private-socket bare add-agent gate to an executable success+failure outcome harness under tools/gate-harness/. Markdown declarations are not enough. Missing marker TMUX_SERVER_DEATH_0544_BANG_ADD_AGENT_OUTCOMES; scanned {} files.",
            candidates.len()
        );
    };
    assert_executable_gate(path);

    let harness = repo_root().join(path);
    let output = Command::new(&harness)
        .arg("--contract-check")
        .output()
        .unwrap_or_else(|error| panic!("B4: run {path} --contract-check: {error}"));
    assert!(
        output.status.success(),
        "B4: {path} --contract-check must pass without a real provider; code={:?} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct FleetClaimCase {
    workspace: PathBuf,
    caller: HermeticTestEnv,
    new_socket: String,
}

impl FleetClaimCase {
    fn new(tag: &str) -> Self {
        let caller = HermeticTestEnv::for_subprocess_with_leader(tag);
        let workspace = caller.workspace("claim");
        let mut tmux = Command::new(hermetic_guard::fixture_tmux_binary());
        caller.configure_command(&mut tmux);
        let info = tmux
            .args(["display-message", "-p", "#{socket_path}"])
            .output()
            .unwrap();
        assert!(info.status.success(), "query live endpoint: {info:?}");
        let new_socket = String::from_utf8(info.stdout).unwrap().trim().to_owned();
        let old_socket = hermetic_guard::short_tmux_socket("old")
            .display()
            .to_string();
        let team_session = format!("team-0544-fleet-{}", std::process::id());
        seed_fleet_state(
            &workspace,
            &old_socket,
            &new_socket,
            &team_session,
            "fixture-caller",
        );
        write_minimal_team_spec(&workspace, &team_session);
        Self {
            workspace,
            caller,
            new_socket,
        }
    }

    fn workspace_str(&self) -> &str {
        self.workspace
            .to_str()
            .expect("workspace path must be utf8")
    }

    fn read_state(&self) -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(self.workspace.join(".team/runtime/state.json"))
                .expect("read state"),
        )
        .expect("parse state")
    }

    fn team_state(&self, team: &str) -> Value {
        self.read_state()
            .pointer(&format!("/teams/{team}"))
            .cloned()
            .unwrap_or_else(|| panic!("team state missing: {team}"))
    }

    fn events(&self) -> String {
        std::fs::read_to_string(self.workspace.join(".team/logs/events.jsonl")).unwrap_or_default()
    }

    fn run_ta(&self, args: &[&str]) -> Output {
        self.caller.run_cli_env(
            &self.workspace,
            args,
            &[("TEAM_AGENT_TEAM_ID", SIBLING_TEAM)],
        )
    }
}

fn seed_fleet_state(
    workspace: &Path,
    old_socket: &str,
    new_socket: &str,
    team_session: &str,
    leader_session: &str,
) {
    let worker = json!({
        "id": WORKER,
        "name": WORKER,
        "provider": "fake",
        "window": WORKER,
        "status": "stopped",
        "owner_team_id": ACTIVE_TEAM
    });
    let fleet_receiver = receiver_json(
        new_socket,
        leader_session,
        STALE_OWNER_PANE,
        STALE_OWNER_PID,
    );
    let fleet_owner = owner_json(new_socket, STALE_OWNER_PANE, STALE_OWNER_PID);
    let current_receiver = receiver_json(old_socket, "old-current-leader", "%44", 44_044);
    let current_owner = owner_json(old_socket, "%44", 44_044);
    team_agent::state::persist::save_runtime_state(
        workspace,
        &json!({
            "active_team_key": ACTIVE_TEAM,
            "session_name": team_session,
            "team_dir": workspace.to_string_lossy().to_string(),
            "spec_path": workspace.join("team.spec.yaml").to_string_lossy().to_string(),
            "tmux_endpoint": old_socket,
            "tmux_socket": old_socket,
            "agents": { WORKER: worker.clone() },
            "leader_receiver": fleet_receiver.clone(),
            "team_owner": fleet_owner.clone(),
            "teams": {
                ACTIVE_TEAM: {
                    "session_name": team_session,
                    "team_dir": workspace.to_string_lossy().to_string(),
                    "spec_path": workspace.join("team.spec.yaml").to_string_lossy().to_string(),
                    "tmux_endpoint": old_socket,
                    "tmux_socket": old_socket,
                    "agents": { WORKER: worker },
                    "leader_receiver": fleet_receiver,
                    "team_owner": fleet_owner
                },
                SIBLING_TEAM: {
                    "session_name": "team-0544-current-preserved",
                    "team_dir": workspace.to_string_lossy().to_string(),
                    "spec_path": workspace.join("team.spec.yaml").to_string_lossy().to_string(),
                    "tmux_endpoint": old_socket,
                    "tmux_socket": old_socket,
                    "agents": {},
                    "leader_receiver": current_receiver,
                    "team_owner": current_owner,
                    "preserved_sibling_marker": "must-remain-byte-identical"
                }
            }
        }),
    )
    .expect("seed fleet state");
}

fn receiver_json(socket: &str, leader_session: &str, pane: &str, pid: u32) -> Value {
    json!({
        "mode": "direct_tmux",
        "status": "attached",
        "provider": "codex",
        "pane_id": pane,
        "pane_pid": pid,
        "session_name": leader_session,
        "window_name": "claude_code",
        "tmux_socket": socket,
        "leader_session_uuid": "leader-0544",
        "owner_epoch": 7,
        "claimed_via": "claim-leader"
    })
}

fn owner_json(socket: &str, pane: &str, pid: u32) -> Value {
    json!({
        "pane_id": pane,
        "provider": "codex",
        "pane_pid": pid,
        "tmux_socket": socket,
        "leader_session_uuid": "leader-0544",
        "machine_fingerprint": "machine-0544-b1",
        "owner_epoch": 7,
        "claimed_via": "claim-leader"
    })
}

fn write_minimal_team_spec(workspace: &Path, team_session: &str) {
    let spec = format!(
        r#"version: 1
team:
  name: "{team}"
  mode: "supervisor_worker"
  objective: "0.5.44 canonical target contract"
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
        team = ACTIVE_TEAM,
        worker = WORKER,
        session = team_session,
        workspace = workspace.display()
    );
    std::fs::write(workspace.join("team.spec.yaml"), &spec).expect("write team.spec.yaml");
    for team in [ACTIVE_TEAM, SIBLING_TEAM] {
        let runtime_spec_dir = workspace.join(".team/runtime").join(team);
        std::fs::create_dir_all(&runtime_spec_dir).expect("create runtime spec dir");
        std::fs::write(runtime_spec_dir.join("team.spec.yaml"), &spec)
            .expect("write runtime team.spec.yaml");
    }
}

fn assert_binding_ok(output: &Output, value: &Value, label: &str) {
    assert!(
        output.status.success() && value.get("ok").and_then(Value::as_bool) == Some(true),
        "{label}: expected ok:true; code={:?} json={value} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_checked_paths_target(value: &Value, team: &str, label: &str) {
    let checked = checked_paths(value);
    assert!(
        checked
            .iter()
            .any(|path| path.contains(&format!("/teams/{team}/"))),
        "{label}: checked_paths must name canonical target team `{team}`; checked_paths={checked:?}; json={value}"
    );
    let other = if team == ACTIVE_TEAM {
        SIBLING_TEAM
    } else {
        ACTIVE_TEAM
    };
    assert!(
        checked
            .iter()
            .all(|path| !path.contains(&format!("/teams/{other}/"))),
        "{label}: checked_paths must not drift to sibling `{other}`; checked_paths={checked:?}; json={value}"
    );
}

fn checked_paths(value: &Value) -> Vec<String> {
    value
        .pointer("/topology_convergence/checked_paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn assert_team_session_ready(value: &Value, expected: Option<bool>, label: &str) {
    let actual = value.get("team_session_ready");
    match expected {
        Some(expected) => assert_eq!(
            actual.and_then(Value::as_bool),
            Some(expected),
            "{label}: claim/takeover JSON must carry additive top-level team_session_ready={expected}; json={value}"
        ),
        None => assert!(
            actual == Some(&Value::Null),
            "{label}: expected team_session_ready:null; json={value}"
        ),
    }
}

fn assert_convergence_event_target_and_readiness(
    case: &FleetClaimCase,
    source: &str,
    team: &str,
    ready: Option<bool>,
) {
    let found = case
        .events()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|event| {
            event.get("event").and_then(Value::as_str)
                == Some("leader_receiver.tmux_endpoint_converged")
                && event.get("source").and_then(Value::as_str) == Some(source)
                && event
                    .get("checked_paths")
                    .and_then(Value::as_array)
                    .is_some_and(|paths| {
                        paths
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|path| path.contains(&format!("/teams/{team}/")))
                    })
                && match ready {
                    Some(expected) => {
                        event.get("team_session_ready").and_then(Value::as_bool) == Some(expected)
                    }
                    None => event.get("team_session_ready") == Some(&Value::Null),
                }
        });
    assert!(
        found,
        "B1: convergence event must carry canonical team `{team}` and team_session_ready={ready:?}; events={}",
        case.events()
    );
}

fn assert_root_and_team_converged(state: &Value, socket: &str, team: &str) {
    assert_eq!(
        state.get("tmux_endpoint").and_then(Value::as_str),
        Some(socket),
        "root tmux_endpoint must converge to caller endpoint; state={state}"
    );
    assert_team_converged(state, socket, team);
}

fn assert_team_converged(state: &Value, socket: &str, team: &str) {
    assert_eq!(
        state
            .pointer(&format!("/teams/{team}/tmux_endpoint"))
            .and_then(Value::as_str),
        Some(socket),
        "teams.{team}.tmux_endpoint must converge to caller endpoint; state={state}"
    );
    assert_eq!(
        state
            .pointer(&format!("/teams/{team}/tmux_socket"))
            .and_then(Value::as_str),
        Some(socket),
        "teams.{team}.tmux_socket must converge to caller endpoint; state={state}"
    );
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

fn visible_commands(help: &str) -> Vec<String> {
    human_catalog::public_command_rows(help)
}

fn candidate_gate_files() -> Vec<(String, String)> {
    let root = repo_root();
    let mut files = Vec::new();
    for relative_dir in [
        "crates/team-agent/tests",
        "crates/team-agent/tests/e2e/cases",
        "tools",
        ".team/artifacts/gate-harness",
    ] {
        let dir = root.join(relative_dir);
        if dir.exists() {
            collect_text_files(&root, &dir, &mut files);
        }
    }
    files
        .into_iter()
        .filter(|(path, _)| !path.ends_with("debt_sweep_0544_contract.rs"))
        .collect()
}

fn assert_executable_gate(path: &str) {
    use std::os::unix::fs::PermissionsExt;

    let full_path = repo_root().join(path);
    let mode = std::fs::metadata(&full_path)
        .unwrap_or_else(|error| panic!("B4: stat executable harness {path}: {error}"))
        .permissions()
        .mode();
    assert!(
        mode & 0o111 != 0,
        "B4: executable gate {path} must have an execute bit set, mode={mode:o}"
    );
}

fn collect_text_files(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).expect("read candidate dir") {
        let path = entry.expect("read candidate entry").path();
        if path.is_dir() {
            collect_text_files(root, &path, out);
            continue;
        }
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if !matches!(
            ext,
            "rs" | "md" | "sh" | "py" | "json" | "toml" | "yaml" | "yml"
        ) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push((relative_path(root, &path), text));
        }
    }
}

fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("team-agent crate should live under crates/team-agent")
        .to_path_buf()
}
