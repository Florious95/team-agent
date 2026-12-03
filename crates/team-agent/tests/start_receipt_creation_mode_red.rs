//! P0-H3-1 RED (INC-1d), through the shipped entry.
//!
//! Contract (L2 `the-start-receipt-states-what-was-spawned-and-whether-the-
//! leader-is-bound`): the canonical receipt wraps every step as
//! `{action, agent, ok, phase, mode, receipt}`; a creation step's `mode` names
//! the session mode it applied (`fresh` for newly spawned teammates), never
//! `unknown`.
//!
//! Only the canonical receipt is observed, so the witness does not depend on
//! how the mode reaches it. A real fake-provider team is created by
//! `team-agent start --json` with an exact-owned fixture caller pane on a
//! private tmux server (no caller pane of the test runner is needed); the
//! team's own tmux server is killed afterwards by its recorded endpoint.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
use hermetic_guard::HermeticTestEnv;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const TEAM_NAME: &str = "inc1dteam";

struct FreshTeam {
    _env: HermeticTestEnv,
    workspace: PathBuf,
}

impl Drop for FreshTeam {
    fn drop(&mut self) {
        let Ok(raw) = fs::read(self.workspace.join(".team/runtime/state.json")) else {
            return;
        };
        let Ok(state) = serde_json::from_slice::<Value>(&raw) else {
            return;
        };
        let mut sockets = Vec::new();
        if let Some(teams) = state["teams"].as_object() {
            for team in teams.values() {
                for key in ["tmux_endpoint", "tmux_socket"] {
                    if let Some(socket) = team[key].as_str() {
                        sockets.push(socket.to_string());
                    }
                }
            }
        }
        sockets.sort();
        sockets.dedup();
        for socket in sockets {
            if Path::new(&socket).exists() {
                let _ = Command::new("tmux")
                    .args(["-S", &socket, "kill-server"])
                    .output();
            }
        }
    }
}

fn write_team_docs(workspace: &Path) {
    fs::create_dir_all(workspace.join("agents")).unwrap();
    fs::write(
        workspace.join("TEAM.md"),
        format!(
            "---\nname: {TEAM_NAME}\nobjective: creation mode contract.\nprovider: fake\n---\n"
        ),
    )
    .unwrap();
    fs::write(
        workspace.join("agents/worker.md"),
        "---\nname: worker\nrole: worker\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nworker.\n",
    )
    .unwrap();
}

#[test]
fn inc1d_canonical_start_creation_step_mode_is_fresh_never_unknown() {
    let env = HermeticTestEnv::for_subprocess_with_leader("inc1d-creation-mode");
    let workspace = env.workspace("inc1d");
    write_team_docs(&workspace);
    let ws = workspace.to_str().unwrap().to_string();
    let output = env.run_cli(&workspace, &["start", "--workspace", &ws, "--json"]);
    let _team = FreshTeam {
        _env: env,
        workspace: workspace.clone(),
    };
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "start --json must emit JSON; stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let steps = value["steps"].as_array().cloned().unwrap_or_default();
    let creation = steps
        .iter()
        .find(|step| {
            step["receipt"]["effects"]["worker_panes_started"]
                .as_array()
                .is_some_and(|started| !started.is_empty())
        })
        .unwrap_or_else(|| {
            panic!("setup: the canonical start must contain a creation step that spawned teammates; receipt={value}")
        });
    assert_eq!(
        creation["ok"], true,
        "setup: the creation step must succeed; step={creation}"
    );
    assert_eq!(
        creation["mode"], "fresh",
        "INC-1d: the canonical receipt's creation step names the session mode it applied \
         (`fresh` for newly spawned teammates), never `unknown`; step action={} mode={}",
        creation["action"], creation["mode"]
    );
}
