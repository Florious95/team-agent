// real-machine isolation: each private tmux server starts with env_clear,
// private HOME and a fixture PATH; TEAM_AGENT_WORKSPACE cannot escape this root.
//! A foreign live terminal can diagnose another team's return path.
//! Both servers have %0; neither that number nor cached identity is authority.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{doctor_link, wait_for_or_panic, TestWorkspace};
use serde_json::Value;
use std::{fs, path::Path, process::Command, time::Duration};

#[test]
fn rt9_doctor_uses_the_real_receiver_on_a_different_socket() {
    let ws = TestWorkspace::new("foreign");
    let binary = Path::new(env!("CARGO_BIN_EXE_team-agent"));
    ws.record_ta_binary(binary);
    let mut path = vec![binary.parent().unwrap().to_owned()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let leader = ws.tmux_root.path().join("leader");
    let observer = ws.tmux_root.path().join("observer");
    let workspace = ws.path().join("视频制作");
    fs::create_dir_all(&workspace).unwrap();
    let run = |socket: &Path, action: &str, file: &str| {
        let mut server = Command::new("tmux");
        server
            .env_clear()
            .env("PATH", std::env::join_paths(&path).unwrap())
            .env("HOME", ws.path())
            .env("SHELL", "/bin/sh")
            .env("LANG", "en_US.UTF-8");
        ws.tmux_root.configure(&mut server);
        if socket == observer {
            server
                .env("TEAM_AGENT_CALLER_PROVIDER", "claude")
                .env("TEAM_AGENT_CALLER_PANE_ID", "%0")
                .env("TEAM_AGENT_CALLER_TMUX_ENDPOINT", &leader);
        }
        let script = format!("team-agent {action} --workspace . --team current --json > {file}.tmp; mv {file}.tmp {file}; exec sleep 60");
        let started = server
            .arg("-S")
            .arg(socket)
            .args([
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                "fixture",
                "-c",
            ])
            .arg(&workspace)
            .args(["-P", "-F", "#{pane_id}", "/bin/sh", "-c", &script])
            .output()
            .unwrap();
        assert!(started.status.success(), "{started:?}");
        ws.register_owned_tmux_socket(socket);
        assert_eq!(started.stdout, b"%0\n");
        wait_for_or_panic(
            file,
            || workspace.join(file).exists(),
            Duration::from_secs(35),
        );
        serde_json::from_slice::<Value>(&fs::read(workspace.join(file)).unwrap()).unwrap()
    };
    let claim = run(&leader, "claim-leader", "claim");
    assert_eq!(claim["ok"], true, "{claim}");
    let state = workspace.join(".team/runtime/state.json");
    let before = fs::read(&state).unwrap();
    let doctor = run(&observer, "doctor", "health");
    assert_eq!(doctor_link(&doctor, "L6")["status"], "PASS", "{doctor}");
    assert!(!doctor.to_string().contains("invalid_caller_tuple"));
    assert_eq!(
        fs::read(state).unwrap(),
        before,
        "doctor must not rebind the leader"
    );
}
