//! Issue #529: the Pi editor generation gate, deterministic (no real Pi).
//!
//! Delivery contract, Pi editor readiness: every start or restart of a managed Pi member on the
//! legacy runtime publishes a NEW `pi_editor_generation` when the installed Pi is 1.6.x, 1.7.x or 1.8.x (the lines
//! verified to install the real editor submit handler before `session_start`). Other Pi versions publish none;
//! their first framed message does not wait (the #572 rescue covers it if it stays in the input box). The Pi leader
//! path is out of this unit's scope and keeps publishing none.
//!
//! Observable: the `pi_editor_generation` of the launch plan the Pi materializer returns for a seat. The installed
//! Pi is a fixture `pi` first on PATH that answers `--version` and `--list-models`. Each run is process-isolated
//! because the fixture changes PATH and HOME.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::lifecycle::launch::pi_mcp::{materialize_pi_plan, PiMaterializeRequest, PiSessionScope};
use crate::provider::McpConfig;

#[path = "../../../tests/support/hermetic.rs"]
mod hermetic_guard;
use hermetic_guard::HermeticTestEnv;

const CHILD: &str = "TEAM_AGENT_TEST_PI_EDITOR_GATE_CHILD";
const PARENT_PID: &str = "TEAM_AGENT_TEST_PI_EDITOR_GATE_PARENT_PID";
const TEST: &str = concat!(
    "lifecycle::tests::pi_editor_generation_gate_red::",
    "pi_editor_generation_is_minted_per_launch_for_verified_pi_lines_only"
);

/// Verified lines: the seat's launch plan publishes a generation, and every launch gets a new one.
const VERIFIED: &[&str] = &["1.6.0", "1.6.1", "1.6.12", "1.7.0", "1.7.3", "1.8.0", "1.8.11"];
/// Unverified lines and look-alikes: no generation.
const UNVERIFIED: &[&str] = &["0.84.4", "1.5.2", "1.9.0", "1.10.0", "1.60.0", "1.80.1", "2.0.0", "2.6.1"];

fn install_fixture_pi(bin: &Path, version: &str) {
    let script = format!(
        "#!/bin/sh\ncase \"${{1-}}\" in\n  --version) printf '{version}\\n' ;;\n  \
         --list-models) printf 'provider model\\nteam-agent qwen3.8-27b\\n' ;;\n  list) exit 64 ;;\n  *) exit 0 ;;\nesac\n"
    );
    let tmp = bin.join("pi.tmp");
    std::fs::write(&tmp, script).expect("write fixture pi");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("make fixture pi executable");
    std::fs::rename(&tmp, bin.join("pi")).expect("publish fixture pi");
}

fn mcp_config(candidate: &Path, workspace: &Path, agent_id: &str) -> McpConfig {
    McpConfig {
        raw: serde_json::json!({
            "team_orchestrator": {
                "command": candidate,
                "args": ["mcp-server"],
                "env": {
                    "TEAM_AGENT_WORKSPACE": workspace,
                    "TEAM_AGENT_ID": agent_id,
                    "TEAM_AGENT_AGENT_ID": agent_id,
                    "TEAM_AGENT_OWNER_TEAM_ID": "team-a",
                    "TEAM_AGENT_AUTH_MODE": "subscription"
                }
            }
        }),
    }
}

/// One launch of `agent_id` on the installed fixture Pi; returns the plan's generation.
fn launch_generation(workspace: &Path, candidate: &Path, agent_id: &str) -> Result<Option<String>, String> {
    let config = mcp_config(candidate, workspace, agent_id);
    let scope = if agent_id == "leader" { PiSessionScope::NativeDefault } else { PiSessionScope::Isolated };
    materialize_pi_plan(PiMaterializeRequest {
        workspace,
        team_id: "team-a",
        agent_id,
        model: None,
        effort: None,
        system_prompt: "editor generation gate fixture",
        team_mcp_tools: &["send_message"],
        mcp_config: &config,
        session_scope: scope,
        session_dir: None,
    })
    .map(|plan| plan.pi_editor_generation)
    .map_err(|error| format!("{error:?}"))
}

#[test]
fn pi_editor_generation_is_minted_per_launch_for_verified_pi_lines_only() {
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().expect("current lib-test executable"))
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env(PARENT_PID, std::process::id().to_string())
            .output()
            .expect("run the editor generation gate in an isolated child test process");
        assert!(
            output.status.success(),
            "isolated editor generation gate child failed: status={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }
    assert_ne!(std::env::var(PARENT_PID).ok(), Some(std::process::id().to_string()),
        "the fixture must not run in the parent lib-test process");

    let hermetic = HermeticTestEnv::enter("pi-editor-gate");
    let fixture = hermetic.root().join("editor-gate-fixture");
    let bin = fixture.join("bin");
    let candidate = fixture.join("candidate/team-agent");
    std::fs::create_dir_all(&bin).expect("create fixture bin");
    std::fs::create_dir_all(candidate.parent().expect("candidate parent")).expect("create candidate parent");
    std::fs::write(&candidate, b"candidate").expect("write candidate fixture");
    let _path = hermetic.with_env("PATH", bin.to_str().expect("fixture PATH is UTF-8"));
    let workspace = hermetic.workspace("gate");

    let mut violations = Vec::new();
    for version in VERIFIED {
        install_fixture_pi(&bin, version);
        let first = launch_generation(&workspace, &candidate, "w1");
        let restart = launch_generation(&workspace, &candidate, "w1");
        match (&first, &restart) {
            (Ok(Some(a)), Ok(Some(b))) if !a.is_empty() && a != b => {}
            (Ok(Some(a)), Ok(Some(b))) if a == b => violations.push(format!(
                "Pi {version}: a restart must publish a NEW pi_editor_generation; both launches published {a:?}")),
            _ => violations.push(format!(
                "Pi {version} is a verified line: every worker launch must publish a pi_editor_generation; \
                 observed first={first:?} restart={restart:?}")),
        }
    }
    for version in UNVERIFIED {
        install_fixture_pi(&bin, version);
        let observed = launch_generation(&workspace, &candidate, "w1");
        if !matches!(observed, Ok(None)) {
            violations.push(format!(
                "Pi {version} is not a verified line: the worker launch must publish no pi_editor_generation; \
                 observed {observed:?}"));
        }
    }
    // Scope guard: the Pi leader delivery path is outside #529.
    for version in ["1.6.1", "1.8.0"] {
        install_fixture_pi(&bin, version);
        let observed = launch_generation(&workspace, &candidate, "leader");
        if !matches!(observed, Ok(None)) {
            violations.push(format!("Pi {version} leader launch must publish no pi_editor_generation; observed {observed:?}"));
        }
    }
    assert!(violations.is_empty(), "\n{} editor generation gate violation(s):\n  - {}\n",
        violations.len(), violations.join("\n  - "));
}
