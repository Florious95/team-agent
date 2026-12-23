//! Teams of recording panes on a private tmux server, driven through the real send command. A tmux
//! shim on that command's PATH can hold, fail or interrupt one physical submission.
#![allow(dead_code)]

#[path = "hermetic.rs"]
pub mod hermetic;
#[path = "task_report.rs"]
pub mod task_report;

use hermetic::HermeticTestEnv;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
pub use task_report::Call;
use task_report::{context_path, set_mode};

pub const TEAM: &str = "alpha";
pub const SEAT: &str = "worker";

const RECEIVER: &str = r#"import os, signal, sys, tty
from pathlib import Path
signal.alarm(110)  # bounded lifetime even if the owning test never drops
name, root = sys.argv[1], Path(sys.argv[2])
tty.setraw(0)
os.write(1, b'\x1b[?2004h')
with (root / ('received-' + name)).open('ab', buffering=0) as out:
    (root / ('ready-' + name)).touch()
    while True:
        data = os.read(0, 65536)
        if not data:
            break
        out.write(data)
"#;

/// What happens to one physical submission. Everything else reaches the real tmux.
#[derive(Clone, Copy)]
pub enum Gate {
    Pass,
    /// Stop right before the paste until release() or abandon().
    Hold,
    /// Fail before anything reaches the pane: provably not submitted.
    FailBefore,
    /// As above, and make the team's inbox directory read-only first.
    FailBeforeAndFreeze,
    /// Fail the paste itself: the effect is unknown.
    FailDuring,
}

const SHIM: &str = r#"#!/bin/sh
dir=${0%/*}
verb=
for arg in "$@"; do
  case "$arg" in load-buffer|paste-buffer) verb=$arg; break ;; esac
done
case "$TASK_GATE:$verb" in
  hold:paste-buffer)
    echo "$PPID" > "$dir/reached.tmp" && mv "$dir/reached.tmp" "$dir/reached"
    n=0
    while [ ! -e "$dir/release" ]; do
      n=$((n + 1))
      if [ -e "$dir/abandon" ] || [ "$n" -gt 1000 ]; then exit 1; fi
      sleep 0.02
    done ;;
  fail-before:load-buffer) cat > /dev/null; exit 1 ;;
  freeze:load-buffer) cat > /dev/null; chmod 555 "$TASK_GATE_FREEZE"; exit 1 ;;
  fail-during:paste-buffer) exit 1 ;;
esac
exec "$(cat "$dir/real-tmux")" "$@"
"#;

pub struct Sent {
    pub code: i32,
    pub body: Value,
    /// stdout and stderr together, for usage refusals.
    pub text: String,
}

impl Sent {
    pub fn id(&self) -> &str {
        self.body["message_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no message id: {}", self.text))
    }

    pub fn assert_submitted(self) -> Self {
        assert_eq!(self.code, 0, "{}", self.text);
        assert_eq!(self.body["status"], json!("sent"), "{}", self.text);
        assert_eq!(self.body["submission"], json!("physical"), "{}", self.text);
        self
    }

    pub fn assert_phase(self, phase: &str) -> Self {
        assert_eq!(self.body["submission"], json!(phase), "{}", self.text);
        self
    }
}

pub struct Rig {
    pub root: PathBuf,
    pub socket: String,
    shim: PathBuf,
    state: Mutex<Value>,
    hermetic: HermeticTestEnv,
}

impl Rig {
    /// One team, one worker.
    pub fn new(tag: &str) -> Self {
        Self::with(tag, &[(TEAM, &[SEAT])])
    }

    pub fn with(tag: &str, teams: &[(&str, &[&str])]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ta-task-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".team/runtime")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("receiver.py"), RECEIVER).unwrap();
        let shim = root.join("shim");
        fs::create_dir(&shim).unwrap();
        fs::write(
            shim.join("real-tmux"),
            hermetic::fixture_tmux_binary().to_str().unwrap(),
        )
        .unwrap();
        fs::write(shim.join("tmux"), SHIM).unwrap();
        set_mode(&shim.join("tmux"), 0o755);
        let rig = Self {
            socket: root.join("tmux.sock").to_string_lossy().into_owned(),
            root,
            shim,
            state: Mutex::new(json!({})),
            hermetic: HermeticTestEnv::for_subprocess_with_leader(&format!("task-{tag}")),
        };
        let mut published = Map::new();
        for (team, seats) in teams {
            let mut agents = Map::new();
            for seat in *seats {
                let (pane, pid) = rig.spawn(&format!("{team}-{seat}"));
                agents.insert(
                    (*seat).into(),
                    json!({"provider": "fake", "status": "running",
                    "window": seat, "pane_id": pane, "pane_pid": pid}),
                );
            }
            let (pane, pid) = rig.spawn(&format!("{team}-leader"));
            published.insert(
                (*team).into(),
                json!({"team_id": team, "team_name": team,
                "status": "running", "tmux_socket": rig.socket,
                "leader": {"pane_id": pane, "pane_pid": pid}, "agents": agents}),
            );
        }
        rig.mutate(|state| {
            *state = json!({"active_team_key": teams[0].0, "tmux_socket": rig.socket,
                "teams": published});
        });
        rig
    }

    pub fn tmux(&self, args: &[&str]) -> String {
        let out = Command::new(hermetic::fixture_tmux_binary())
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .args(["-S", &self.socket, "-f", "/dev/null"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "FIXTURE: tmux {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A new recording pane; its bytes land in received(name).
    pub fn spawn(&self, name: &str) -> (String, u32) {
        let root = self.root.to_str().unwrap();
        let program = format!("exec python3 '{root}/receiver.py' '{name}' '{root}'");
        let verb: &[&str] = if Path::new(&self.socket).exists() {
            &["new-window", "-d", "-t", "rig"]
        } else {
            &["new-session", "-d", "-x", "120", "-y", "40", "-s", "rig"]
        };
        let mut args = verb.to_vec();
        args.extend(["-P", "-F", "#{pane_id} #{pane_pid}", "-c", root, &program]);
        let line = self.tmux(&args);
        let (pane, pid) = line.split_once(' ').expect("pane id and pid");
        let ready = self.root.join(format!("ready-{name}"));
        wait_until("the recording pane is ready", || ready.exists());
        (pane.to_owned(), pid.parse().unwrap())
    }

    pub fn mutate(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state);
        fs::write(self.root.join(".team/runtime/state.json"), state.to_string()).unwrap();
    }

    pub fn mutate_seat(&self, seat: &str, change: impl FnOnce(&mut Value)) {
        self.mutate(|state| change(&mut state["teams"][TEAM]["agents"][seat]));
    }

    pub fn pane(&self, seat: &str) -> String {
        let state = self.state.lock().unwrap();
        state["teams"][TEAM]["agents"][seat]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    pub fn received(&self, name: &str) -> String {
        let bytes = fs::read(self.root.join(format!("received-{name}"))).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn wait_received(&self, name: &str, needle: &str) {
        wait_until(&format!("{name} receives {needle:?}"), || {
            self.received(name).contains(needle)
        });
    }

    /// The real command under the fixture's own caller terminal, with a scripted tmux on PATH.
    pub fn command(&self, args: &[&str], gate: Gate) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        let mut path = self.shim.clone().into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        command
            .args(args)
            .current_dir(&self.root)
            .env("PATH", path)
            .env("TASK_GATE_FREEZE", self.root.join(".team/inbox").join(TEAM))
            .env(
                "TASK_GATE",
                match gate {
                    Gate::Pass => "pass",
                    Gate::Hold => "hold",
                    Gate::FailBefore => "fail-before",
                    Gate::FailBeforeAndFreeze => "freeze",
                    Gate::FailDuring => "fail-during",
                },
            );
        // This may replace the command, keeping only arguments, directory and environment.
        self.hermetic.configure_command(&mut command);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn send_command(&self, args: &[&str], gate: Gate) -> Command {
        let mut argv = vec!["send"];
        argv.extend(args);
        argv.extend(["--workspace", self.root.to_str().unwrap(), "--json"]);
        self.command(&argv, gate)
    }

    /// send with exactly these arguments, plus workspace and --json.
    pub fn send_exact(&self, args: &[&str], gate: Gate) -> Sent {
        finish(self.send_command(args, gate).spawn().unwrap())
    }

    /// send SEAT body --detail with extra flags.
    pub fn send(&self, body: &str, extra: &[&str], gate: Gate) -> Sent {
        let mut args = vec![SEAT, body, "--team", TEAM, "--detail"];
        args.extend(extra);
        self.send_exact(&args, gate)
    }

    /// Submit body as task and require that it really was submitted.
    pub fn assign(&self, task: &str, body: &str) -> Sent {
        self.send(body, &["--task", task], Gate::Pass).assert_submitted()
    }

    /// A send that is stopped right before its paste. The returned pid is the sending process.
    pub fn send_held(&self, body: &str, extra: &[&str]) -> (Child, u32) {
        for name in ["reached", "release", "abandon"] {
            let _ = fs::remove_file(self.shim.join(name));
        }
        let mut args = vec![SEAT, body, "--team", TEAM, "--detail"];
        args.extend(extra);
        let child = self.send_command(&args, Gate::Hold).spawn().unwrap();
        let reached = self.shim.join("reached");
        wait_until("the send reaches its paste", || reached.exists());
        let pid = fs::read_to_string(reached).unwrap().trim().parse().unwrap();
        (child, pid)
    }

    pub fn release(&self, child: Child) -> Sent {
        fs::write(self.shim.join("release"), "").unwrap();
        finish(child)
    }

    /// SIGKILL the held sender; its paste never happens.
    pub fn kill_held(&self, child: Child, pid: u32) {
        let killed = Command::new("/bin/kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap();
        assert!(killed.success(), "FIXTURE: the held sender {pid} was not running");
        fs::write(self.shim.join("abandon"), "").unwrap();
        assert_ne!(finish(child).code, 0);
    }

    pub fn report(&self, arguments: Value) -> Call {
        task_report::call(&self.root, TEAM, SEAT, arguments)
    }

    /// A minimal report without a task id.
    pub fn report_plain(&self, summary: &str) -> Call {
        self.report(json!({"status": "success", "summary": summary}))
    }

    pub fn report_for(&self, task: &str, summary: &str) -> Call {
        self.report(json!({"status": "success", "summary": summary, "task_id": task}))
    }

    pub fn open(&self) -> Vec<(String, String)> {
        task_report::open(&self.root, TEAM, SEAT)
    }

    pub fn open_ids(&self) -> Vec<String> {
        task_report::open_ids(&self.root, TEAM, SEAT)
    }

    pub fn results(&self) -> Vec<Value> {
        task_report::results(&self.root, TEAM)
    }

    pub fn result(&self, id: &str) -> Value {
        self.results()
            .into_iter()
            .find(|record| record["message_id"] == id)
            .unwrap_or_else(|| panic!("the receipt names a stored result: {id}"))
    }

    pub fn context(&self) -> PathBuf {
        context_path(&self.root, TEAM, SEAT)
    }

    pub fn team_inbox(&self) -> PathBuf {
        self.root.join(".team/inbox").join(TEAM)
    }

    /// Stored messages exactly as committed, not as the reader projects them.
    pub fn frames(&self, seat: &str) -> Vec<Value> {
        let mut paths: Vec<_> = fs::read_dir(self.team_inbox().join(seat))
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .collect();
        paths.sort();
        paths
            .iter()
            .flat_map(|path| {
                let text = fs::read_to_string(path).unwrap();
                text.lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap()["data"].clone())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn frame(&self, seat: &str, body: &str) -> Value {
        let mut found: Vec<_> = self
            .frames(seat)
            .into_iter()
            .filter(|frame| frame["content"] == body)
            .collect();
        assert_eq!(found.len(), 1, "exactly one stored message {body:?}: {found:?}");
        found.remove(0)
    }

    /// Every durable message, result and task byte, and the runtime state. Lock files are not data.
    pub fn durable(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(directory).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, files);
                } else if path.extension().is_none_or(|ext| ext != "lock") {
                    files.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(&self.root.join(".team/inbox"), &mut files);
        let state = self.root.join(".team/runtime/state.json");
        files.insert(state.clone(), fs::read(state).unwrap());
        files
    }

    /// A refusal with this message that changes nothing durable.
    pub fn refuse(&self, arguments: Value, message: &str) {
        let before = self.durable();
        self.report(arguments).assert_refused(message);
        assert_eq!(
            self.durable(),
            before,
            "a refused report changes nothing: {message}"
        );
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::write(self.shim.join("abandon"), "");
        let _ = Command::new(hermetic::fixture_tmux_binary())
            .args(["-S", &self.socket, "kill-server"])
            .output();
        set_mode(&self.team_inbox(), 0o700);
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn finish(child: Child) -> Sent {
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    Sent {
        code: out.status.code().unwrap_or(-1),
        body: serde_json::from_str(&stdout).unwrap_or(Value::Null),
        text: format!("{stdout}{}", String::from_utf8_lossy(&out.stderr)),
    }
}

pub fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
