//! A resident `team-agent mcp-server` is a protocol shell. Every tool call runs in a fresh
//! `team-agent mcp-tool-once` resolved on the session's PATH at call time, so replacing that
//! binary serves an already-running member's very next call without restarting anything.
//! The start-time capture still runs the server's own image, and a bound call is accepted
//! only from a direct `team-agent mcp-server` parent that names the same workspace.
//!
//! PATH holds a shim named `team-agent` that records its arguments under a tag and then
//! becomes the build under test, so each call shows which PATH binary answered it.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/memory_fixture.rs"]
mod memory_fixture;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use hermetic::{fixture_tmux_binary, HermeticTestEnv};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const ANSWER: Duration = Duration::from_secs(60);
const EOF_EXIT: Duration = Duration::from_secs(10);

fn status_call() -> Value {
    json!({"name": "get_team_status", "arguments": {}})
}

/// Replace `dir/team-agent` atomically, as an installer does.
fn install_shim(dir: &Path, tag: &str, log: &Path) {
    let next = dir.join(".team-agent.next");
    std::fs::write(
        &next,
        format!(
            "#!/bin/sh\nprintf '%s %s\\n' '{tag}' \"$*\" >> '{}'\nexec '{BIN}' \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(next, dir.join("team-agent")).unwrap();
}

fn calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn private_server(root: &Path) -> PathBuf {
    let dir = root.join("server-image");
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("team-agent");
    std::fs::copy(BIN, &image).unwrap();
    image
}

/// A directory that resolves only the fixture tools, never `team-agent`.
fn tools(root: &Path) -> PathBuf {
    let dir = root.join("tools");
    std::fs::create_dir_all(&dir).unwrap();
    symlink(fixture_tmux_binary(), dir.join("tmux")).unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("python3"))
        .find(|path| path.is_file())
        .expect("python3 drives the fixture terminal");
    symlink(python, dir.join("python3")).unwrap();
    dir
}

fn search_path(dirs: &[&Path]) -> String {
    let path = std::env::join_paths(
        dirs.iter()
            .map(|dir| dir.to_path_buf())
            .chain(["/usr/bin".into(), "/bin".into()]),
    )
    .unwrap()
    .into_string()
    .unwrap();
    for dir in std::env::split_paths(&path).skip(dirs.len()) {
        assert!(
            !dir.join("team-agent").exists(),
            "fixture PATH must not reach {}",
            dir.display()
        );
    }
    path
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Value>,
}

impl Session {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn team-agent mcp-server");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, frames) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let frame: Value = serde_json::from_str(&line).expect("every frame is JSON");
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            frames,
        }
    }

    fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{request}").unwrap();
        stdin.flush().unwrap();
        let frame = self
            .frames
            .recv_timeout(ANSWER)
            .unwrap_or_else(|_| panic!("no answer to {method} #{id}"));
        assert_eq!(
            frame["id"],
            json!(id),
            "{method} must answer its own id: {frame}"
        );
        frame
    }

    fn open(&mut self) {
        let init = self.rpc(1, "initialize", json!({"protocolVersion": "2024-11-05"}));
        assert!(init.get("result").is_some(), "initialize: {init}");
        let list = self.rpc(2, "tools/list", json!({}));
        assert!(list["result"]["tools"].is_array(), "tools/list: {list}");
    }

    fn finish(mut self) -> ExitStatus {
        drop(self.stdin.take());
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                started.elapsed() < EOF_EXIT,
                "server did not exit after stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server with no captured identity, started from a private copy of the build.
struct Unbound {
    env: HermeticTestEnv,
    ws: PathBuf,
    image: PathBuf,
    shims: PathBuf,
    log: PathBuf,
}

impl Unbound {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(tag);
        let ws = env.workspace("ws");
        memory_fixture::seed_runtime_state(&ws, 0);
        let image = private_server(env.root());
        let shims = env.root().join("path");
        std::fs::create_dir_all(&shims).unwrap();
        let log = env.root().join("calls.log");
        Self {
            env,
            ws,
            image,
            shims,
            log,
        }
    }

    fn start(&self, path: &str) -> Session {
        let mut command = Command::new(&self.image);
        command
            .args(["mcp-server", "--workspace"])
            .arg(&self.ws)
            .current_dir(&self.ws)
            .env_clear()
            .env("HOME", self.env.home())
            .env("PATH", path);
        Session::start(command)
    }

    fn worker_line(&self, tag: &str) -> String {
        format!("{tag} mcp-tool-once --workspace {}", self.ws.display())
    }
}

#[test]
#[serial_test::serial(env)]
fn each_tool_call_runs_the_team_agent_on_path_at_call_time() {
    let rig = Unbound::new("fwd-path");
    install_shim(&rig.shims, "v1", &rig.log);
    let mut session = rig.start(&search_path(&[&rig.shims]));
    session.open();
    assert_eq!(
        calls(&rig.log),
        Vec::<String>::new(),
        "start-up capture, initialize and tools/list stay on the server's own image"
    );

    let first = session.rpc(3, "tools/call", status_call());
    assert!(
        first.get("result").is_some(),
        "tool call answered by a worker: {first}"
    );
    assert_eq!(
        calls(&rig.log),
        [rig.worker_line("v1")],
        "the tool call must run the `team-agent` resolved on PATH, not the server's own image"
    );

    install_shim(&rig.shims, "v2", &rig.log);
    let second = session.rpc(4, "tools/call", status_call());
    assert!(
        second.get("result").is_some(),
        "tool call after the PATH swap: {second}"
    );
    assert_eq!(
        calls(&rig.log),
        [rig.worker_line("v1"), rig.worker_line("v2")],
        "replacing the PATH binary must serve the very next call without a restart"
    );
    assert!(session.finish().success());
}

#[test]
#[serial_test::serial(env)]
fn calls_keep_working_after_the_server_image_is_removed() {
    let rig = Unbound::new("fwd-removed");
    install_shim(&rig.shims, "v1", &rig.log);
    let mut session = rig.start(&search_path(&[&rig.shims]));
    session.open();
    std::fs::remove_dir_all(rig.image.parent().unwrap()).unwrap();

    let frame = session.rpc(3, "tools/call", status_call());
    assert!(
        frame.get("result").is_some(),
        "with `team-agent` on PATH a removed server image must not fail the call: {frame}"
    );
    assert_eq!(calls(&rig.log), [rig.worker_line("v1")]);
    assert!(session.finish().success());
}

#[test]
#[serial_test::serial(env)]
fn a_path_without_team_agent_fails_only_that_call() {
    let rig = Unbound::new("fwd-missing");
    let mut session = rig.start(&search_path(&[&rig.shims]));
    session.open();

    let frame = session.rpc(3, "tools/call", status_call());
    assert_eq!(
        (frame["error"].clone(), frame.get("result").is_some()),
        (
            json!({"code": -32603, "message": "MCP tool worker failed"}),
            false
        ),
        "no runnable `team-agent` on PATH must fail that call, not use the server's own image: {frame}"
    );
    let list = session.rpc(4, "tools/list", json!({}));
    assert!(
        list["result"]["tools"].is_array(),
        "the session keeps serving: {list}"
    );
    assert!(
        session.finish().success(),
        "stdin EOF still ends the session cleanly"
    );
}

/// A member whose terminal carrier is recorded, so a server it starts captures `worker-a`.
struct Seat {
    term: HermeticTestEnv,
    ws: PathBuf,
}

impl Seat {
    fn new(tag: &str) -> Self {
        let term = HermeticTestEnv::for_subprocess_with_leader(tag);
        let ws = term.workspace("ws");
        std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
        let mut team = json!({
            "team_key": "alpha", "team_id": "alpha",
            "agents": {
                "worker-a": {"owner_team_id": "alpha", "status": "running"},
                "peer-c": {"owner_team_id": "alpha", "status": "running"}
            }
        });
        term.bind_worker(&mut team["agents"]["worker-a"]);
        std::fs::write(
            ws.join(".team/runtime/state.json"),
            serde_json::to_vec(&json!({"active_team_key": "alpha", "teams": {"alpha": team}}))
                .unwrap(),
        )
        .unwrap();
        Self { term, ws }
    }

    /// Run `program` inside the member's terminal, beneath its recorded carrier.
    fn in_terminal(&self, program: &Path) -> Command {
        self.term
            .worker_command(program.to_str().unwrap(), &self.ws)
    }

    fn inbox(&self, recipient: &str) -> Vec<Value> {
        let output = Command::new(BIN)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.ws)
            .current_dir(&self.ws)
            .args(["inbox", recipient, "-n", "50", "--workspace"])
            .arg(&self.ws)
            .args(["--team", "alpha", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "inbox: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        value["messages"].as_array().cloned().unwrap_or_default()
    }
}

fn send_line(content: &str) -> String {
    json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
           "params": {"name": "send_message",
                      "arguments": {"to": "peer-c", "content": content, "mailbox": true}}})
    .to_string()
}

fn run(mut command: Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn assert_refused(output: &Output, case: &str) {
    let accepted = output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|frame| frame["result"]["isError"] == json!(false));
    assert!(
        !accepted,
        "{case}: a binding from this parent must be refused; got {output:?}"
    );
}

#[test]
#[serial_test::serial(env)]
fn a_server_at_another_path_keeps_its_identity_for_calls_run_from_path() {
    let seat = Seat::new("fwd-bound");
    let image = private_server(seat.term.root());
    let shims = seat.term.root().join("path");
    std::fs::create_dir_all(&shims).unwrap();
    let log = seat.term.root().join("calls.log");
    install_shim(&shims, "v1", &log);
    let tools = tools(seat.term.root());

    let mut command = seat.in_terminal(&image);
    command
        .args(["mcp-server", "--workspace"])
        .arg(&seat.ws)
        .env("PATH", search_path(&[&shims, &tools]));
    let mut session = Session::start(command);
    session.open();
    let list = session.rpc(5, "tools/list", json!({}));
    assert!(
        list["result"]["tools"][0]["description"]
            .as_str()
            .is_some_and(|text| text.ends_with("Team Agent team: alpha.")),
        "the server captured its team at start: {list}"
    );
    assert_eq!(
        calls(&log),
        Vec::<String>::new(),
        "capture stays on the server's own image"
    );

    let frame = session.rpc(
        6,
        "tools/call",
        json!({"name": "send_message",
               "arguments": {"to": "peer-c", "content": "served from PATH", "mailbox": true}}),
    );
    assert_eq!(
        frame["result"]["isError"],
        json!(false),
        "a bound call run by the PATH binary (a different file from the server image) keeps the \
         captured identity: {frame}"
    );
    assert_eq!(
        calls(&log),
        [format!(
            "v1 mcp-tool-once --workspace {}",
            seat.ws.display()
        )]
    );
    let messages = seat.inbox("peer-c");
    assert_eq!(messages.len(), 1, "{messages:?}");
    let stored = messages[0].to_string();
    assert!(
        stored.contains("served from PATH") && stored.contains("worker-a"),
        "{stored}"
    );
    assert!(session.finish().success());
}

#[test]
#[serial_test::serial(env)]
fn only_a_team_agent_mcp_server_parent_on_the_same_workspace_may_hand_over_a_binding() {
    let seat = Seat::new("fwd-forge");
    let real = PathBuf::from(BIN);

    let mut capture = seat.in_terminal(&real);
    capture.args(["mcp-tool-once", "--workspace"]).arg(&seat.ws);
    let captured = run(capture, b"\0\n");
    let receipt = String::from_utf8(captured.stdout.clone()).unwrap();
    let receipt = receipt.trim_end_matches('\n');
    let binding: Value = serde_json::from_str(receipt).unwrap_or_else(|_| panic!("{captured:?}"));
    assert_eq!(
        (binding["team"].clone(), binding["agent"].clone()),
        (json!("alpha"), json!("worker-a"))
    );
    let header = format!("\0{receipt}\n{}\n", send_line("forged hand-over"));

    let mut direct = seat.in_terminal(&real);
    direct.args(["mcp-tool-once", "--workspace"]).arg(&seat.ws);
    assert_refused(
        &run(direct, header.as_bytes()),
        "the member's own process, not a server",
    );

    // A parent whose argv0 is named `team-agent`, running a shell that hands the header on.
    let forge_dir = seat.term.root().join("forge");
    std::fs::create_dir_all(&forge_dir).unwrap();
    let forge = forge_dir.join("team-agent");
    symlink("/bin/bash", &forge).unwrap();
    let header_file = seat.term.root().join("header");
    std::fs::write(&header_file, &header).unwrap();
    let other = seat.term.workspace("other");
    let script =
        r#""$FORGE_REAL" mcp-tool-once --workspace "$FORGE_WS" < "$FORGE_HEADER"; exit $?"#;
    for (case, role, named) in [
        (
            "an mcp-server parent naming another workspace",
            "mcp-server",
            &other,
        ),
        (
            "a team-agent parent that is not a tool server",
            "coordinator",
            &seat.ws,
        ),
    ] {
        let mut parent = seat.in_terminal(&forge);
        parent
            .args(["-c", script, role, "--workspace"])
            .arg(named)
            .env("FORGE_REAL", BIN)
            .env("FORGE_WS", &seat.ws)
            .env("FORGE_HEADER", &header_file);
        assert_refused(&run(parent, b""), case);
    }
    assert_eq!(
        seat.inbox("peer-c"),
        Vec::<Value>::new(),
        "a refused hand-over stores nothing"
    );

    // Servers up to 0.7.4 hand over `null` when nothing was captured; it stays readable.
    let mut legacy = seat.in_terminal(&real);
    legacy.args(["mcp-tool-once", "--workspace"]).arg(&seat.ws);
    let request =
        json!({"jsonrpc": "2.0", "id": 17, "method": "tools/call", "params": status_call()});
    let output = run(legacy, format!("\0null\n{request}\n").as_bytes());
    assert!(matches!(output.status.code(), Some(0 | 2)), "{output:?}");
    let frame: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    assert_eq!(frame["id"], json!(17), "{frame}");
    assert!(frame.get("result").is_some(), "{frame}");
}
