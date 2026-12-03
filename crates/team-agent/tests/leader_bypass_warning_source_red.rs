//! P0-H1-6a RED: the "bypass flag present but no role declares it" warning comes from the leader's own
//! launch, not from the argument list of the `team-agent` command the leader runs.
//!
//! Contract (wiki L2 `backend:lifecycle/permission-bypass-at-start-comes-only-from-each-role-document`,
//! Boundary Rules): "When the leader that runs the start was itself launched with a bypass flag (its
//! provider's own argument list, not the argument list of the `team-agent` command it runs) containing
//! `--dangerously-skip-permissions`, ... and no role of the team declares `true`, the start writes the
//! warning event `dangerously_flag_present_but_no_role_declared` and continues; it changes no teammate's
//! launch."
//!
//! Witness shape (black box, hermetic): a fake Claude leader runs in a pane of a private, test-owned tmux
//! server, exactly as a provider leader does: its process argument list is
//! `claude --dangerously-skip-permissions` (or no flag in the control case), it carries the leader
//! identity a provider launch exports (`TEAM_AGENT_LEADER_PROVIDER=claude_code` and a session uuid), and
//! it runs the shipped `team-agent start --from ... --json` as its own child, the way a leader's tool
//! call does. Teammates use the built-in fake provider. No real provider and no caller pane of the test
//! runner are involved; every tmux server is test-owned and killed afterwards.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic::HermeticTestEnv) {}

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use serial_test::serial;

const WARNING: &str = "dangerously_flag_present_but_no_role_declared";

fn tmux_binary() -> PathBuf {
    hermetic::fixture_tmux_binary()
}

struct LeaderRun {
    events: Vec<Value>,
    receipt: String,
}

/// Start `team` from its role folder through a fake leader whose own argument list is `leader_args`.
fn start_through_fake_leader(tag: &str, leader_args: &str, role_bypass: bool) -> LeaderRun {
    let env = hermetic::HermeticTestEnv::enter(tag);
    env.scrub_tmux();
    env.assert_no_real_tmux();
    let workspace = env.workspace(tag);
    let team_dir = workspace.join("roles");
    fs::create_dir_all(team_dir.join("agents")).unwrap();
    fs::write(team_dir.join("TEAM.md"), "---\nname: bypassteam\nobjective: Leader bypass warning contract.\nprovider: fake\n---\n\nTeam.\n").unwrap();
    fs::write(
        team_dir.join("agents/w.md"),
        format!(
            "---\nname: w\nrole: Worker\nprovider: fake\nmodel: null\nauth_mode: subscription\ndangerously_skip_permissions: {role_bypass}\ntools:\n  - mcp_team\n---\n\nWorker.\n"
        ),
    )
    .unwrap();

    let leader_bin = env.root().join("leaderbin");
    fs::create_dir_all(&leader_bin).unwrap();
    let out = env.root().join("start-receipt.txt");
    let done = env.root().join("start-done");
    let script = leader_bin.join("claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n# Fake provider leader: argv is `claude {leader_args}`; it runs the start as its own child.\n\"{bin}\" start --from \"{team}\" --workspace \"{ws}\" --team bypassteam --json > \"{out}\" 2>&1\necho \"exit=$?\" >> \"{out}\"\n: > \"{done}\"\nexec sleep 60\n",
            bin = env!("CARGO_BIN_EXE_team-agent"),
            team = team_dir.display(),
            ws = workspace.display(),
            out = out.display(),
            done = done.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let tmux_tmpdir = PathBuf::from(std::env::var_os("TMUX_TMPDIR").expect("hermetic TMUX_TMPDIR"));
    let leader_socket = tmux_tmpdir.join(format!("ta43-h16a-{}.sock", std::process::id()));
    let command = format!("{} {leader_args}", script.display());
    let status = Command::new(tmux_binary())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", env.home())
        .env("TMUX_TMPDIR", &tmux_tmpdir)
        .env("LANG", "en_US.UTF-8")
        .arg("-S")
        .arg(&leader_socket)
        .args(["-f", "/dev/null", "new-session", "-d", "-s", "fakeleader", "-x", "200", "-y", "50", "-c"])
        .arg(&workspace)
        .args(["-e", "TEAM_AGENT_LEADER_PROVIDER=claude_code", "-e", "TEAM_AGENT_LEADER_SESSION_UUID=6f2c2a8e5b1d4c3f9a7e0b1c2d3e4f5a"])
        .arg(&command)
        .status()
        .expect("start the fake leader's private tmux server");
    assert!(status.success(), "setup: fake leader tmux session failed to start");
    env.register_owned_tmux_socket(&leader_socket);

    let deadline = Instant::now() + Duration::from_secs(90);
    while !done.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let receipt = fs::read_to_string(&out).unwrap_or_default();
    // Tear down the team's own worker server (test-owned, under the hermetic TMUX_TMPDIR).
    if let Ok(state) = fs::read(workspace.join(".team/runtime/state.json")) {
        if let Ok(state) = serde_json::from_slice::<Value>(&state) {
            let mut endpoints: Vec<String> = Vec::new();
            for pointer in ["/tmux_endpoint", "/teams/bypassteam/tmux_endpoint"] {
                if let Some(endpoint) = state.pointer(pointer).and_then(Value::as_str) {
                    endpoints.push(endpoint.to_string());
                }
            }
            for endpoint in endpoints {
                if Path::new(&endpoint).starts_with(&tmux_tmpdir) {
                    let _ = Command::new(tmux_binary()).arg("-S").arg(&endpoint).arg("kill-server").status();
                }
            }
        }
    }
    assert!(done.exists(), "setup: the fake leader's start did not finish within 90 s; receipt so far:\n{receipt}");
    let events = fs::read_to_string(workspace.join(".team/logs/events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    LeaderRun { events, receipt }
}

fn warnings(run: &LeaderRun) -> usize {
    run.events
        .iter()
        .filter(|event| event.get("event").and_then(Value::as_str) == Some(WARNING))
        .count()
}

fn assert_start_reached_launch(run: &LeaderRun) {
    assert!(
        run.events.iter().any(|event| event.get("event").and_then(Value::as_str) == Some("launch.phase")),
        "setup: the start must reach the team launch; receipt:\n{}",
        run.receipt
    );
}

#[test]
#[serial(env)]
fn a_leader_launched_with_bypass_gets_the_warning_when_no_role_declares_bypass() {
    let run = start_through_fake_leader("p0h1-6a-bypass", "--dangerously-skip-permissions", false);
    assert_start_reached_launch(&run);
    assert_eq!(
        warnings(&run),
        1,
        "bypass L2 violated: the leader that runs the start was launched with --dangerously-skip-permissions (its provider's \
         own argument list) and no role declares bypass, so the start writes exactly one `{WARNING}` event; events={:?}\nreceipt:\n{}",
        run.events.iter().filter_map(|event| event.get("event").and_then(Value::as_str)).collect::<Vec<_>>(),
        run.receipt
    );
}

#[test]
#[serial(env)]
fn a_leader_launched_without_bypass_gets_no_warning() {
    let run = start_through_fake_leader("p0h1-6a-plain", "", false);
    assert_start_reached_launch(&run);
    assert_eq!(warnings(&run), 0, "bypass L2: a leader launched without a bypass flag gets no `{WARNING}` event; receipt:\n{}", run.receipt);
}

#[test]
#[serial(env)]
fn a_role_that_declares_bypass_suppresses_the_warning() {
    let run = start_through_fake_leader("p0h1-6a-role", "--dangerously-skip-permissions", true);
    assert_start_reached_launch(&run);
    assert_eq!(warnings(&run), 0, "bypass L2: when a role declares `true` no `{WARNING}` event is written; receipt:\n{}", run.receipt);
}
