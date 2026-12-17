//! CLI calls originate in a real tmux shell, not a replay of its environment.
//! Only the fixture's private server has synthetic input. CLI argv is untouched.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::{wait_for_or_panic, TestWorkspace};
use serde_json::Value;
use std::{fs, path::PathBuf, process::Command, time::Duration};

const START: &str = "team-agent start echo --provider fake --model fake --bypass false --workspace . --team song-build --json";

struct Terminal {
    ws: TestWorkspace,
    socket: PathBuf,
}

impl Terminal {
    fn tmux(&self) -> Command {
        let mut command = Command::new("tmux");
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_team-agent"));
        let mut paths = vec![binary.parent().unwrap().to_owned()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        command
            .env_clear()
            .env("HOME", self.ws.path())
            .env("TMPDIR", self.ws.path())
            .env("SHELL", "/bin/sh")
            .env("LANG", "en_US.UTF-8")
            .env("PATH", std::env::join_paths(paths).unwrap())
            .current_dir(self.ws.path())
            .arg("-S")
            .arg(&self.socket);
        self.ws.tmux_root.configure(&mut command);
        command
    }

    fn new(poison: bool) -> Self {
        let ws = TestWorkspace::new("caller");
        ws.record_ta_binary(std::path::Path::new(env!("CARGO_BIN_EXE_team-agent")));
        let socket = ws.tmux_root.path().join("caller");
        let root = Self { ws, socket };
        let mut server = root.tmux();
        if poison {
            server.envs([
                ("TEAM_AGENT_CALLER_PROVIDER", "claude"),
                ("TEAM_AGENT_CALLER_PANE_ID", "%1"),
                (
                    "TEAM_AGENT_CALLER_TMUX_ENDPOINT",
                    root.socket.to_str().unwrap(),
                ),
                ("TEAM_AGENT_ID", "opus-dev"),
                ("TEAM_AGENT_AGENT_ID", "opus-dev"),
                ("TEAM_AGENT_OWNER_TEAM_ID", "current"),
                ("TEAM_AGENT_WORKSPACE", "/old-workspace"),
                ("TEAM_AGENT_AUTH_MODE", "subscription"),
                ("TEAM_AGENT_LEADER_BYPASS", "0"),
            ]);
        }
        let out = server
            .args([
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                "caller",
                "sleep 90",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        root.ws.register_owned_tmux_socket(&root.socket);
        // Make %1 real, then retire it. The invoking shell will be %9.
        for n in 1..=8 {
            let pane = root.window("sleep 90");
            assert_eq!(pane, format!("%{n}"));
            assert!(root
                .tmux()
                .args(["kill-pane", "-t", &pane])
                .status()
                .unwrap()
                .success());
        }
        root
    }

    fn window(&self, script: &str) -> String {
        let result = self
            .tmux()
            .args(["new-window", "-d", "-P", "-F", "#{pane_id}", "-c"])
            .arg(self.ws.path())
            .args(["/bin/sh", "-c", script])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    }

    fn run(&self, script: &str) {
        let shell =
            format!("exec 2>err; env > inherited; {{ {script}; }}; echo $? > done; exec sleep 60");
        assert_eq!(self.window(&shell), "%9");
        wait_for_or_panic(
            "caller shell completed",
            || self.ws.path().join("done").exists(),
            Duration::from_secs(45),
        );
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.ws.path().join(file)).unwrap_or_default()
    }

    fn receipt(&self, file: &str) -> Value {
        let raw = self.read(file);
        serde_json::from_str(&raw)
            .unwrap_or_else(|_| panic!("{file}: {raw}; stderr: {}", self.read("err")))
    }
}

fn first_start(poison: bool) {
    let fixture = Terminal::new(poison);
    fixture.run(&format!("{START} > start && team-agent send echo unique-note --team song-build --detail --json > sent && team-agent doctor --team song-build --workspace . --json > doctor"));
    let inherited = fixture.read("inherited");
    assert!(inherited.lines().any(|l| l == "TMUX_PANE=%9"));
    assert_eq!(
        inherited
            .lines()
            .filter(|l| l.starts_with("TEAM_AGENT_"))
            .count(),
        if poison { 9 } else { 0 }
    );
    let start = fixture.receipt("start");
    assert_eq!(
        start["ok"], true,
        "initial terminal must be admitted: {start}"
    );
    let state = fixture.ws.read_state();
    let team = &state["teams"]["song-build"];
    assert_eq!(team["team_owner"]["pane_id"], "%9", "{team}");
    assert_eq!(team["leader_receiver"]["pane_id"], "%9");
    assert!(team.get("parent_team_key").is_none_or(Value::is_null));
    let sent = fixture.receipt("sent");
    assert_eq!(sent["live"], true, "{sent}");
    let doctor = fixture.receipt("doctor");
    assert_eq!(
        framework::doctor_link(&doctor, "L6")["status"],
        "PASS",
        "{doctor}"
    );
    if poison {
        let global = fixture
            .tmux()
            .args(["show-environment", "-g", "TEAM_AGENT_CALLER_PANE_ID"])
            .output()
            .unwrap();
        assert_eq!(global.stdout, b"TEAM_AGENT_CALLER_PANE_ID=%1\n");
    }
}

#[test]
fn independent_terminal_without_framework_environment() {
    first_start(false);
}

#[test]
fn inherited_retired_worker_cannot_block_an_independent_terminal() {
    first_start(true);
}

#[test]
fn doctor_checks_the_live_return_path_not_the_retired_worker() {
    let fixture = Terminal::new(true);
    fixture.run("team-agent claim-leader --team current --json > claim && team-agent doctor --workspace . --team current --json > doctor");
    let claim = fixture.receipt("claim");
    assert_eq!(claim["ok"], true, "{claim}");
    let doctor = fixture.receipt("doctor");
    assert_eq!(
        framework::doctor_link(&doctor, "L6")["status"],
        "PASS",
        "{doctor}"
    );
    assert!(!doctor.to_string().contains("TEAM_AGENT_CALLER_"));
}

#[test]
fn actual_process_in_another_live_pane_cannot_borrow_a_terminal() {
    let fixture = Terminal::new(false);
    // %0 is alive on the correct server but does not own this command.
    fixture.run(&format!("export TMUX_PANE=%0; {START} > start"));
    let start = fixture.receipt("start");
    assert_eq!(start["ok"], false, "borrowed live pane accepted: {start}");
    assert!(
        start.to_string().contains("invalid_caller_tuple"),
        "{start}"
    );
    assert!(!fixture.ws.state_json_path().exists());
}
