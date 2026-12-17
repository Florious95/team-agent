//! ---
//! purpose: 回归——clone-agent 分身保留源席 tools，编译 spec 不投影 tools
//! contract:
//!   provides:
//!     - name: clone_agent_preserves_source_tools
//!       what: 真跑 clone-agent 后，dynamic-role-files 保留源席 tools，runtime spec 不投影 tools
//!   requires:
//!     - name: source-six-set-vs-leader-three-set
//!       what: 同一 team 里 leader 三件套 + 源席六件套的共享冲突面
//! boundary:
//!   - 不扩权：源席故意三件套时分身仍是那三件
//!   - 不改 add-agent / approval / clone 产品路径
//! maturity: wired
//! ---

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::{json, Value as JsonValue};

use crate::hermetic as hermetic_guard;
use hermetic_guard::HermeticTestEnv;

use team_agent::model::yaml::Value;

const TEAM_NAME: &str = "g1ct";
const SOURCE: &str = "src_worker";
const CLONE: &str = "new_worker";
const NARROW: &str = "narrow_src";
const NARROW_CLONE: &str = "narrow_clone";

const SIX: &[&str] = &[
    "execute_bash",
    "fs_list",
    "fs_read",
    "fs_write",
    "mcp_team",
    "provider_builtin",
];
const THREE: &[&str] = &["fs_list", "fs_read", "mcp_team"];
const OBSERVED_AGENT_IDS: &[&str] = &[CLONE, NARROW_CLONE];
const DIAGNOSTIC_FILE: &str = "clone-agent-presence.jsonl";

struct Case {
    env: HermeticTestEnv,
    workspace: PathBuf,
}

impl Case {
    fn start() -> Self {
        ensure_team_agent_cli();
        let env = HermeticTestEnv::enter_with_leader("g1ct");
        let workspace = env.workspace("ws");
        write_team_docs(&workspace);
        Self { env, workspace }
    }

    fn ws(&self) -> &str {
        self.workspace.to_str().expect("ws utf8")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.env.run_cli(&self.workspace, args)
    }

    /// Test-only bounded observation. It records only fixed fixture IDs,
    /// selected team, managed-role presence, and event type/sequence/time;
    /// never serializes state/spec/role contents or environment values.
    fn observe(&self, phase: &str) {
        let selected =
            crate::state::projection::select_runtime_state(&self.workspace, Some(TEAM_NAME)).ok();
        let raw = crate::state::persist::load_runtime_state(&self.workspace).ok();
        let selected_team = selected
            .as_ref()
            .and_then(|state| {
                state
                    .get("team_key")
                    .or_else(|| state.get("active_team_key"))
            })
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        let selected_agents = selected.as_ref().and_then(|state| state.get("agents"));
        let raw_agents = raw.as_ref().and_then(|state| state.get("agents"));
        let team_agents = raw
            .as_ref()
            .and_then(|state| state.get("teams"))
            .and_then(|teams| teams.get(TEAM_NAME))
            .and_then(|team| team.get("agents"));
        let record = json!({
            "phase": phase,
            "observed_at": chrono::Utc::now().to_rfc3339(),
            "selected_read": selected.is_some(),
            "raw_state_read": raw.is_some(),
            "selected_team": selected_team,
            "presence": {
                "selected_agents": fixed_presence(selected_agents),
                "raw_agents": fixed_presence(raw_agents),
                "team_agents": fixed_presence(team_agents),
                "managed_roles": managed_role_presence(&self.workspace),
            },
            "events": relevant_event_marks(&self.workspace),
        });
        let path = self
            .workspace
            .join(".team")
            .join("diagnostics")
            .join(DIAGNOSTIC_FILE);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{record}");
        }
    }

    fn shutdown(&self) {
        let _ = self.run(&[
            "stop",
            "--workspace",
            self.ws(),
            "--team",
            TEAM_NAME,
            "--json",
        ]);
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// `cargo test --lib` does not build `bin/team-agent`. Hermetic CLI
/// lookup then panics and impl_check.sh sees 1 FAILED. Build the bin
/// into the same CARGO_TARGET_DIR the lib test already uses.
fn ensure_team_agent_cli() {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_team-agent") {
        assert!(
            std::path::Path::new(&path).is_file(),
            "CARGO_BIN_EXE_team-agent missing: {path}"
        );
        return;
    }
    let bin = std::env::current_exe()
        .expect("test exe")
        .parent()
        .and_then(|deps| deps.parent())
        .map(|target| target.join("team-agent"))
        .expect("target/debug/team-agent");
    if bin.is_file() {
        return;
    }
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = std::process::Command::new(&cargo)
        .args([
            "build",
            "-p",
            "team-agent",
            "--bin",
            "team-agent",
            "--manifest-path",
        ])
        .arg(std::path::Path::new(&manifest).join("Cargo.toml"))
        .status()
        .unwrap_or_else(|e| panic!("spawn {cargo} build: {e}"));
    assert!(
        status.success(),
        "{cargo} build -p team-agent --bin team-agent failed: {status}"
    );
    assert!(
        bin.is_file(),
        "team-agent still missing after cargo build: {}",
        bin.display()
    );
}

fn write_team_docs(workspace: &Path) {
    std::fs::create_dir_all(workspace.join("agents")).expect("agents dir");
    std::fs::write(
        workspace.join("TEAM.md"),
        format!(
            "---\nname: {TEAM_NAME}\nobjective: clone-agent tools preservation\nprovider: fake\n---\n"
        ),
    )
    .expect("TEAM.md");
    write_role(workspace, SOURCE, SIX);
    write_role(workspace, NARROW, THREE);
}

fn write_role(workspace: &Path, name: &str, tools: &[&str]) {
    let tools_yaml = tools
        .iter()
        .map(|tool| format!("  - {tool}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        workspace.join("agents").join(format!("{name}.md")),
        format!(
            "---\nname: {name}\nrole: {name}\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n{tools_yaml}\n---\n\n{name} body.\n"
        ),
    )
    .expect("role doc");
}

fn fixed_presence(agents: Option<&JsonValue>) -> JsonValue {
    let mut result = serde_json::Map::new();
    for agent_id in OBSERVED_AGENT_IDS {
        let present = agents
            .and_then(JsonValue::as_object)
            .is_some_and(|entries| entries.contains_key(*agent_id));
        result.insert((*agent_id).to_string(), JsonValue::Bool(present));
    }
    JsonValue::Object(result)
}

fn managed_role_presence(workspace: &Path) -> JsonValue {
    let managed = workspace.join(".team").join("dynamic-role-files");
    let mut result = serde_json::Map::new();
    for agent_id in OBSERVED_AGENT_IDS {
        result.insert(
            (*agent_id).to_string(),
            JsonValue::Bool(managed.join(format!("{agent_id}.md")).is_file()),
        );
    }
    JsonValue::Object(result)
}

fn relevant_event_marks(workspace: &Path) -> JsonValue {
    let events = crate::event_log::EventLog::new(workspace)
        .tail(256)
        .unwrap_or_default();
    let mut marks = Vec::new();
    for (sequence, event) in events.into_iter().enumerate() {
        let Some(event_name) = event.get("event").and_then(JsonValue::as_str) else {
            continue;
        };
        let event_agent = ["agent_id", "source_agent_id", "new_agent_id", "as_agent_id"]
            .into_iter()
            .find_map(|field| {
                event
                    .get(field)
                    .and_then(JsonValue::as_str)
                    .filter(|value| OBSERVED_AGENT_IDS.contains(value))
            });
        let Some(agent_id) = event_agent else {
            continue;
        };
        marks.push(json!({
            "sequence": sequence,
            "sequence_scope": "tail_256",
            "event": event_name,
            "agent": agent_id,
            "ts": event.get("ts").and_then(JsonValue::as_str),
        }));
    }
    JsonValue::Array(marks)
}

fn role_tools(path: &Path) -> BTreeSet<String> {
    let (meta, _) = team_agent::compiler::read_front_matter(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let items = meta
        .get("tools")
        .and_then(Value::as_list)
        .unwrap_or_else(|| panic!("{} missing tools list", path.display()));
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn set_of(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn load_runtime_spec(workspace: &Path) -> Value {
    let runtime = workspace.join(".team").join("runtime");
    let spec = std::fs::read_dir(&runtime)
        .expect("runtime dir")
        .flatten()
        .map(|entry| entry.path().join("team.spec.yaml"))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("runtime spec missing"));
    team_agent::model::yaml::loads(&std::fs::read_to_string(&spec).expect("spec"))
        .expect("parse spec")
}

fn spec_projects_tools(workspace: &Path, agent: &str) -> bool {
    let parsed = load_runtime_spec(workspace);
    let agents = parsed
        .get("agents")
        .and_then(Value::as_list)
        .expect("spec agents");
    for row in agents {
        if row.get("id").and_then(Value::as_str) == Some(agent) {
            return row.get("tools").is_some();
        }
    }
    panic!("agent {agent} missing from runtime spec");
}

fn leader_spec_projects_tools(workspace: &Path) -> bool {
    load_runtime_spec(workspace)
        .get("leader")
        .expect("spec leader")
        .get("tools")
        .is_some()
}

fn clone_ok(case: &Case, source: &str, dest: &str, phase: &str) {
    case.observe(&format!("{phase}_before"));
    let out = case.run(&[
        "clone-agent",
        source,
        "--as",
        dest,
        "--workspace",
        case.ws(),
        "--team",
        TEAM_NAME,
        "--json",
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    case.observe(&format!("{phase}_after"));
    assert!(
        out.status.success(),
        "clone-agent {source} --as {dest} must exit 0; code={:?} stderr={stderr} stdout={stdout}",
        out.status.code()
    );
}

/// clone 后分身 role 保留源席 tools；编译 spec 不投影 tools。
#[test]
#[serial_test::serial(env)]
fn clone_agent_preserves_source_tools() {
    if HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let case = Case::start();
    let qs = case.run(&[
        // 1d2d4d5a: preserve the role declarations through the public start surface.
        "start", "--from",
        case.ws(),
        "--workspace",
        case.ws(),
        "--team",
        TEAM_NAME,
        "--json",
    ]);
    case.observe("after_quick_start");
    let spec = case
        .workspace
        .join(".team")
        .join("runtime")
        .read_dir()
        .ok()
        .and_then(|entries| {
            entries
                .flatten()
                .find(|e| e.path().join("team.spec.yaml").is_file())
        });
    assert!(
        spec.is_some(),
        "quick-start must leave a runtime spec (fixture team); stderr={} stdout={}",
        String::from_utf8_lossy(&qs.stderr),
        String::from_utf8_lossy(&qs.stdout)
    );

    assert!(
        !spec_projects_tools(&case.workspace, SOURCE),
        "compiled source spec must not project tools metadata"
    );
    assert!(
        !leader_spec_projects_tools(&case.workspace),
        "compiled leader spec must not project tools metadata"
    );

    clone_ok(&case, SOURCE, CLONE, "first_clone");

    let source_role = role_tools(&case.workspace.join("agents").join(format!("{SOURCE}.md")));
    let clone_role = role_tools(
        &case
            .workspace
            .join(".team")
            .join("dynamic-role-files")
            .join(format!("{CLONE}.md")),
    );
    assert_eq!(
        clone_role, source_role,
        "clone role tools must equal source; source={source_role:?} clone={clone_role:?}"
    );
    assert!(
        !spec_projects_tools(&case.workspace, CLONE),
        "compiled clone spec must not project tools metadata"
    );

    let narrow_source_role = role_tools(&case.workspace.join("agents").join(format!("{NARROW}.md")));
    assert_eq!(narrow_source_role, set_of(THREE), "narrow source fixture");
    clone_ok(&case, NARROW, NARROW_CLONE, "second_clone");
    let narrow_clone_role = role_tools(
        &case
            .workspace
            .join(".team")
            .join("dynamic-role-files")
            .join(format!("{NARROW_CLONE}.md")),
    );
    assert_eq!(
        narrow_clone_role, narrow_source_role,
        "narrow clone role must keep the three-set (preserve, do not widen); got={narrow_clone_role:?}"
    );
    assert!(
        !spec_projects_tools(&case.workspace, NARROW_CLONE),
        "compiled narrow clone spec must not project tools metadata"
    );

    case.shutdown();
}
