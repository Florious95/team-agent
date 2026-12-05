#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
//! A Pi seat's Team tools keep one fixed server name, `team_orchestrator`, on
//! every extension load: the first start, each `/reload`, and the load after a
//! restart re-materializes the seat. Tool names sit in the provider's cached
//! prompt prefix, so any per-load part would break the prompt cache.
//! The generated extension runs in a Node/Bun child against a fixture Pi host.

#[path = "../../../tests/support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate as team_agent;
use team_agent::lifecycle::launch::pi_mcp::{write_pi_wrapper, PiWrapperRequest};
use team_agent::provider::McpConfig;

const FIXED_NAME: &str = "team_orchestrator";
const TOOLS: [&str; 3] = ["send_message", "report_result", "get_team_status"];
const CHILD: &str = "TEAM_AGENT_TEST_PI_FIXED_NAME_CHILD";

/// Each case mutates HOME through HermeticTestEnv, so it runs alone in a child test process.
fn isolated(case: &str, body: fn()) {
    if std::env::var(CHILD).as_deref() == Ok(case) {
        body();
        return;
    }
    let output = Command::new(std::env::current_exe().expect("lib-test executable"))
        .args([
            "--exact",
            &format!("lifecycle::tests::pi_mcp_fixed_name_red::{case}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, case)
        .output()
        .expect("run the Pi fixed-name case in an isolated test process");
    assert!(
        output.status.success(),
        "isolated {case} failed: status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

struct Seat {
    hermetic: HermeticTestEnv,
    workspace: PathBuf,
    candidate: PathBuf,
    wrapper: PathBuf,
    agent_id: &'static str,
}

impl Seat {
    fn new(tag: &str, agent_id: &'static str) -> Self {
        let hermetic = HermeticTestEnv::enter(tag);
        let workspace = hermetic.workspace("pi-fixed-name");
        let candidate = workspace.join("candidate/team-agent");
        std::fs::create_dir_all(candidate.parent().unwrap()).expect("create candidate parent");
        std::fs::write(&candidate, b"candidate").expect("write candidate fixture");
        let wrapper = workspace.join(format!(".team/runtime/pi/team-a/{agent_id}/team-mcp.ts"));
        Self {
            hermetic,
            workspace,
            candidate,
            wrapper,
            agent_id,
        }
    }

    /// Materializes the seat's extension, as a fresh start or a restart does.
    fn materialize(&self) {
        let config = McpConfig {
            raw: json!({
                "team_orchestrator": {
                    "command": self.candidate,
                    "args": ["mcp-server", "--workspace", self.workspace],
                    "env": {
                        "TEAM_AGENT_WORKSPACE": self.workspace,
                        "TEAM_AGENT_ID": self.agent_id,
                        "TEAM_AGENT_AGENT_ID": self.agent_id,
                        "TEAM_AGENT_OWNER_TEAM_ID": "team-a"
                    }
                }
            }),
        };
        let written = write_pi_wrapper(PiWrapperRequest {
            destination: &self.wrapper,
            candidate_executable: &self.candidate,
            mcp_config: &config,
            team_id: "team-a",
            agent_id: self.agent_id,
            workspace: &self.workspace,
            include_tools: &TOOLS,
        })
        .expect("materialize the Pi seat extension");
        assert_eq!(written, self.wrapper);
    }

    /// One Pi process: each entry of `loads` is one extension load of the seat wrapper.
    fn run_pi(&self, mode: &str, loads: usize, label: &str) -> Value {
        let system_path = std::env::var_os("PATH").expect("test PATH");
        let runner = ["bun", "node"]
            .iter()
            .find_map(|name| {
                std::env::split_paths(&system_path)
                    .map(|dir| dir.join(name))
                    .find(|path| path.is_file())
            })
            .expect("the Pi host fixture requires Bun or Node.js (>=22)");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lifecycle/tests/fixtures");
        let receipt = self
            .workspace
            .join(format!(".team/test-evidence/pi-fixed-name-{label}.json"));
        std::fs::create_dir_all(receipt.parent().unwrap()).expect("create receipt directory");
        let mut command = Command::new(runner);
        command
            .arg(fixtures.join("pi_mcp_reload_host.mjs"))
            .arg(mode)
            .arg(&receipt)
            .arg(&self.workspace)
            .arg(fixtures.join("pi_mcp_proxy_bridge.mjs"));
        for _ in 0..loads {
            command.arg(&self.wrapper);
        }
        let output = command
            .current_dir(&self.workspace)
            .env("HOME", self.hermetic.home())
            .env_remove("TEAM_AGENT_LEADER_SESSION_UUID")
            .output()
            .expect("run the Pi host fixture");
        assert!(
            output.status.success(),
            "Pi host fixture failed ({label}): status={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        serde_json::from_slice(&std::fs::read(&receipt).expect("Pi host receipt"))
            .expect("parse Pi host receipt")
    }
}

fn loads(receipt: &Value) -> Vec<Value> {
    receipt["loads"].as_array().expect("loads").clone()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("string array")
        .iter()
        .map(|item| item.as_str().expect("string").to_string())
        .collect()
}

fn direct_names() -> Vec<String> {
    TOOLS
        .iter()
        .map(|tool| format!("mcp__{FIXED_NAME}__{tool}"))
        .collect()
}

/// Every direct load registers exactly the fixed name and exposes exactly its three tools.
fn assert_direct_loads(seat: &str, what: &str, loads: &[Value]) {
    let attempted: Vec<Vec<String>> = loads
        .iter()
        .map(|load| strings(&load["attempts"]))
        .collect();
    assert!(
        attempted.iter().all(|names| names.as_slice() == [FIXED_NAME]),
        "{seat}: every extension load ({what}) must register the fixed Team server name {FIXED_NAME} exactly once; registered names per load = {attempted:?}"
    );
    for (index, load) in loads.iter().enumerate() {
        assert_eq!(
            load["error"],
            Value::Null,
            "{seat}: load {index} failed: {}",
            load["error"]
        );
        let mut active = strings(&load["activeTools"]);
        active.sort();
        let mut expected = direct_names();
        expected.sort();
        assert_eq!(
            active, expected,
            "{seat}: load {index} must expose exactly one set of the three Team tools"
        );
        assert_eq!(
            strings(&load["registeredDuringLoad"]),
            [FIXED_NAME],
            "{seat}: load {index} holds one Team registration"
        );
        assert!(
            strings(&load["registeredAfterShutdown"]).is_empty(),
            "{seat}: load {index} must release its registration on session_shutdown before the next load"
        );
    }
}

/// The wire-binding section Pi appends to the system prompt is byte-identical on every load.
fn assert_identical_wire(seat: &str, loads: &[Value], needles: &[String]) {
    let prompts: Vec<&str> = loads
        .iter()
        .map(|load| load["wirePrompt"].as_str().expect("wire-binding prompt"))
        .collect();
    assert!(
        prompts.windows(2).all(|pair| pair[0] == pair[1]),
        "{seat}: the Team MCP wire-binding prompt section must be byte-identical across loads; got {prompts:#?}"
    );
    assert!(
        prompts[0].starts_with("BASE PROMPT\n\n# Team Agent MCP wire binding\n"),
        "{seat}: {:?}",
        prompts[0]
    );
    for needle in needles {
        assert!(
            prompts[0].contains(needle.as_str()),
            "{seat}: wire binding must name {needle}: {:?}",
            prompts[0]
        );
    }
    // Only the prefix is fixed: the binding still names send_message and get_team_status only.
    assert!(
        prompts.iter().all(|prompt| !prompt.contains("report_result")),
        "{seat}: the Team MCP wire binding names send_message and get_team_status only and never report_result: {:?}",
        prompts[0]
    );
}

#[test]
fn a_pi_worker_keeps_one_fixed_team_tool_name_across_reload_and_resumed_restart() {
    isolated(
        "a_pi_worker_keeps_one_fixed_team_tool_name_across_reload_and_resumed_restart",
        || {
            let seat = Seat::new("pi-fixed-name-worker", "worker-a");
            seat.materialize();
            let first_process = seat.run_pi("direct", 2, "start-and-reload");
            // A restart re-materializes the seat and a new Pi process resumes the session.
            seat.materialize();
            let resumed = seat.run_pi("direct", 1, "resumed-restart");
            let all: Vec<Value> = loads(&first_process)
                .into_iter()
                .chain(loads(&resumed))
                .collect();
            assert_eq!(all.len(), 3);
            assert_direct_loads("Pi worker", "start, /reload, resumed restart", &all);
            assert_identical_wire(
                "Pi worker",
                &all,
                &[
                    format!("mcp__{FIXED_NAME}__send_message"),
                    format!("mcp__{FIXED_NAME}__get_team_status"),
                ],
            );
            assert_eq!(
                strings(&first_process["unregistrations"]),
                [FIXED_NAME, FIXED_NAME]
            );
        },
    );
}

#[test]
fn a_pi_leader_seat_registers_the_same_fixed_team_tool_name() {
    isolated(
        "a_pi_leader_seat_registers_the_same_fixed_team_tool_name",
        || {
            let seat = Seat::new("pi-fixed-name-leader", "leader");
            seat.materialize();
            let receipt = seat.run_pi("direct", 2, "leader-start-and-reload");
            let loads = loads(&receipt);
            assert_direct_loads("Pi leader", "start, /reload", &loads);
            assert_identical_wire(
                "Pi leader",
                &loads,
                &[format!("mcp__{FIXED_NAME}__send_message")],
            );
        },
    );
}

#[test]
fn a_pi_proxy_surface_uses_the_fixed_inner_team_tool_names() {
    isolated(
        "a_pi_proxy_surface_uses_the_fixed_inner_team_tool_names",
        || {
            let seat = Seat::new("pi-fixed-name-proxy", "worker-a");
            seat.materialize();
            let receipt = seat.run_pi("proxy", 2, "proxy-start-and-reload");
            let loads = loads(&receipt);
            let bridged: Vec<String> = receipt["bridge"]["registrations"]
                .as_array()
                .expect("bridge registrations")
                .iter()
                .map(|registration| {
                    registration["name"]
                        .as_str()
                        .expect("bridge name")
                        .to_string()
                })
                .collect();
            assert_eq!(
            bridged,
            [FIXED_NAME, FIXED_NAME],
            "Pi proxy surface: every load (start, /reload) must register the fixed Team server name {FIXED_NAME} through the loaded bridge"
        );
            for (index, load) in loads.iter().enumerate() {
                assert_eq!(
                    load["error"],
                    Value::Null,
                    "proxy load {index} failed: {}",
                    load["error"]
                );
            }
            assert_identical_wire(
                "Pi proxy surface",
                &loads,
                &[
                    format!("\"tool\":\"{FIXED_NAME}_send_message\""),
                    format!("\"tool\":\"{FIXED_NAME}_get_team_status\""),
                ],
            );
            assert_eq!(
                strings(&receipt["bridge"]["disposals"]),
                [FIXED_NAME, FIXED_NAME],
                "each load disposes its own registration"
            );
        },
    );
}

#[test]
fn a_pi_load_that_cannot_register_the_fixed_name_fails_closed_without_another_name() {
    isolated(
        "a_pi_load_that_cannot_register_the_fixed_name_fails_closed_without_another_name",
        || {
            let seat = Seat::new("pi-fixed-name-refused", "worker-a");
            seat.materialize();
            let receipt = seat.run_pi("refuse", 1, "refused-registration");
            let load = &loads(&receipt)[0];
            assert_eq!(
            strings(&load["attempts"]),
            [FIXED_NAME],
            "a refused registration must have tried only the fixed name {FIXED_NAME}, with no fallback name"
        );
            let error = load["error"]
                .as_str()
                .expect("the refused load fails its session_start");
            assert!(
            error.starts_with("Pi Team MCP unavailable at registration; receipt "),
            "a refused registration fails the seat with the existing unavailable line: {error:?}"
        );
            assert_eq!(
                load["aborted"],
                json!(true),
                "the refused load aborts the run"
            );
            assert_eq!(
                load["shutDown"],
                json!(true),
                "the refused load shuts the session down"
            );
            assert!(
                load.get("wirePrompt").is_none(),
                "no wire binding is offered after a refused registration"
            );
        },
    );
}
