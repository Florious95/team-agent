//! Overlapping team commands must leave a state file that agrees with what is running.
//!
//! Two leaders work in one workspace through the real CLI, private tmux servers and
//! fake-provider teams. A race is replayed by pausing the running `stop` process, as a
//! busy scheduler or a sleeping laptop would. No state is edited and no output faked.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod terminal;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use team_agent::platform::file_lock::{try_lock_once_nonblocking, unlock};
use terminal::HermeticTestEnv;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const LIMIT: Duration = Duration::from_secs(30);

struct Leader {
    pane: String,
    channel: PathBuf,
}

struct Workspace {
    // Closes every tmux server below the root, then removes the root.
    _owned: terminal::proc_guard::TmuxRoot,
    root: PathBuf,
    ws: PathBuf,
    first: Leader,
    second: Leader,
}

/// A CLI command that is still running, with the PID of the real CLI process.
struct Running {
    relay: Option<Child>,
    pid: i32,
}

struct Reply {
    code: i32,
    json: Value,
    text: String,
}

impl Reply {
    fn of(output: Output) -> Self {
        let text = format!(
            "exit {:?}\n{}{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Self {
            code: output.status.code().expect("CLI exit code"),
            json: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
            text,
        }
    }

    fn ok(self) -> Self {
        assert!(self.code == 0 && self.json["ok"] != false, "{}", self.text);
        self
    }
}

impl Running {
    fn signal(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.pid, signal) }, 0, "signal CLI");
    }

    fn finish(mut self) -> Reply {
        let relay = self.relay.take().expect("running relay");
        Reply::of(relay.wait_with_output().unwrap())
    }

    fn done(&mut self) -> bool {
        let relay = self.relay.as_mut().expect("running relay");
        relay.try_wait().unwrap().is_some()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Only an unfinished command still holds its relay: never leave it paused.
        if let Some(mut relay) = self.relay.take() {
            if matches!(relay.try_wait(), Ok(None)) {
                unsafe { libc::kill(self.pid, libc::SIGKILL) };
            }
            let _ = relay.wait();
        }
    }
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // The tmux reaper would wait on these relay sockets, which are not tmux servers.
        for leader in [&self.first, &self.second] {
            let _ = fs::remove_file(&leader.channel);
        }
    }
}

impl Workspace {
    fn new() -> Self {
        let owned = terminal::proc_guard::TmuxRoot::new();
        let root = owned.path().canonicalize().unwrap();
        let ws = root.join("w");
        for dir in ["w", "home", "tt", "tmp"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let first = Self::leader(&root, "one", &["new-session", "-s", "leaders"]);
        let second = Self::leader(&root, "two", &["new-window", "-t", "leaders:"]);
        Self {
            _owned: owned,
            root,
            ws,
            first,
            second,
        }
    }

    fn leader(root: &Path, name: &str, target: &[&str]) -> Leader {
        let channel = root.join(name);
        let mut tmux = Command::new(terminal::fixture_tmux_binary());
        tmux.args(["-u", "-f", "/dev/null", "-S"])
            .arg(root.join("s"))
            .args(target)
            .args(["-d", "-n", name, "-c"])
            .arg(root)
            .env("HOME", root.join("home"))
            .env_remove("TMUX")
            .env_remove("TMUX_PANE");
        Leader {
            pane: HermeticTestEnv::start_driver(&mut tmux, &channel, BIN),
            channel,
        }
    }

    fn command(&self, who: &Leader, args: &[&str]) -> Command {
        let args = [args, &["--json"]].concat();
        let mut command = HermeticTestEnv::driver_client(&who.channel, &args, &self.ws);
        // The relay is not part of the workspace that stop takes stock of.
        command
            .current_dir(&self.root)
            .env("PANE_TEST_CWD", &self.ws)
            .env("HOME", self.root.join("home"))
            .env(
                "PATH",
                terminal::path_with_test_binary(std::env::var_os("PATH")),
            )
            .env("LANG", "C")
            .env("TERM", "xterm-256color")
            .env("SHELL", "/bin/sh")
            .env("TMPDIR", self.root.join("tmp"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", self.root.join("agenda"))
            .env("TMUX_TMPDIR", self.root.join("tt"))
            .env("TMUX", format!("{},1,0", self.root.join("s").display()))
            .env("TMUX_PANE", &who.pane)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, who: &Leader, args: &[&str]) -> Reply {
        Reply::of(self.command(who, args).output().unwrap())
    }

    /// Launch `stop --team TEAM` from the first leader and find the real CLI process.
    fn begin_stop(&self, team: &str) -> Running {
        let mut command = self.command(&self.first, &["stop", "--team", team]);
        let relay = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut running = Running {
            relay: Some(relay),
            pid: 0,
        };
        let argv = format!("{BIN} stop --team {team} ");
        let scope = self.ws.to_str().unwrap();
        running.pid = wait_for("the stop process", || {
            let table = Command::new("/bin/ps")
                .args(["-ww", "-axo", "pid=,command="])
                .output()
                .unwrap();
            String::from_utf8_lossy(&table.stdout)
                .lines()
                .filter_map(|line| line.trim_start().split_once(' '))
                .find(|(_, args)| args.trim_start().starts_with(&argv) && args.contains(scope))
                .map(|(pid, _)| pid.parse().unwrap())
        });
        running
    }

    fn start_team(&self, who: &Leader, team: &str) -> Reply {
        let spec = self.root.join(format!("spec-{team}"));
        fs::create_dir_all(spec.join("agents")).unwrap();
        fs::write(
            spec.join("TEAM.md"),
            format!(
                "---\nname: {team}\nobjective: overlap\nprovider: fake\n\
                 display_backend: none\n---\nTeam.\n"
            ),
        )
        .unwrap();
        fs::write(
            spec.join("agents/worker.md"),
            "---\nname: worker\nrole: worker\nprovider: fake\nmodel: fake\n\
             auth_mode: subscription\ndangerously_skip_permissions: false\n\
             tools:\n  - mcp_team\n---\nWorker.\n",
        )
        .unwrap();
        let spec = spec.to_str().unwrap();
        self.run(who, &["start", "--from", spec, "--team", team])
    }

    fn state_path(&self) -> PathBuf {
        self.ws.join(".team/runtime/state.json")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.state_path()).unwrap()).unwrap()
    }

    fn worker_pid(&self, team: &str) -> i32 {
        let state = self.state();
        let pid = &state["teams"][team]["agents"]["worker"]["pane_pid"];
        i32::try_from(pid.as_i64().expect("worker pane PID")).unwrap()
    }

    /// Panes that `leaders` offers for this team.
    fn listed_leaders(&self, team: &str) -> Vec<String> {
        let reply = self.run(&self.second, &["leaders"]).ok();
        reply.json["leaders"]
            .as_array()
            .expect("leaders list")
            .iter()
            .filter(|row| row["team_key"] == team)
            .map(|row| row["pane_id"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn assert_team_is_managed(space: &Workspace, who: &Leader, team: &str, pid: i32) {
    assert!(alive(pid), "the worker of team {team} is running");
    let status = space.run(who, &["status", "--team", team]);
    let stop = space.run(who, &["stop", "--team", team]);
    let gone = Instant::now() + Duration::from_secs(5);
    while alive(pid) && Instant::now() < gone {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        status.code == 0 && stop.code == 0 && !alive(pid),
        "team {team} started successfully but can no longer be managed; \
         worker {pid} still running: {}\nstatus: {}\nstop: {}\nteams on disk: {:?}",
        alive(pid),
        status.text,
        stop.text,
        space.state()["teams"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
}

/// Pause `stop` once it has read the state for its last write (handing the primary
/// view to team b) but has not written it. False if that brief moment was missed.
fn pause_before_last_write(space: &Workspace, stop: &mut Running) -> bool {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(space.ws.join(".team/runtime/state-save.lock"))
        .unwrap();
    let released = |state: &Value| {
        state["teams"]["a"]["status"] == "shutdown"
            && state["teams"]["a"]["leader_receiver"].is_null()
    };
    let mut seen = 0;
    while !stop.done() {
        let inode = fs::metadata(space.state_path()).map_or(seen, |meta| meta.ino());
        if inode == seen {
            continue;
        }
        seen = inode;
        if !released(&space.state()) {
            continue;
        }
        if !try_lock_once_nonblocking(&lock).unwrap() {
            return false;
        }
        // Stop now queues for the save lock, as behind any other writer. It retries
        // every 50 ms for two seconds, so it is queued well before this wait ends.
        std::thread::sleep(Duration::from_millis(200));
        let paused = !stop.done() && space.state()["active_team_key"] == "a";
        if paused {
            stop.signal(libc::SIGSTOP);
        }
        unlock(&lock).unwrap();
        return paused;
    }
    false
}

#[test]
fn a_team_started_while_another_team_stops_stays_on_record() {
    // Missing the pause point says nothing about the product, so try a new workspace.
    for attempt in 1..=20 {
        let space = Workspace::new();
        space.start_team(&space.first, "b").ok();
        space.start_team(&space.first, "a").ok();
        let sibling = space.worker_pid("b");

        let mut stop = space.begin_stop("a");
        if !pause_before_last_write(&space, &mut stop) {
            stop.finish().ok();
            continue;
        }
        println!("paused stop on attempt {attempt}");
        space.start_team(&space.second, "c").ok();
        let worker = space.worker_pid("c");
        stop.signal(libc::SIGCONT);
        stop.finish().ok();

        assert!(alive(sibling), "stopping team a must not touch team b");
        assert_team_is_managed(&space, &space.second, "c", worker);
        return;
    }
    panic!("fixture: stop was never paused before its last write");
}

#[test]
fn teams_started_and_stopped_in_turn_stay_on_record() {
    let space = Workspace::new();
    space.start_team(&space.first, "b").ok();
    space.start_team(&space.first, "a").ok();
    let sibling = space.worker_pid("b");
    let stopped = space.worker_pid("a");
    space.run(&space.first, &["stop", "--team", "a"]).ok();
    assert!(!alive(stopped) && alive(sibling), "only team a stops");
    space.start_team(&space.second, "c").ok();
    let worker = space.worker_pid("c");
    assert_team_is_managed(&space, &space.second, "c", worker);
    assert_team_is_managed(&space, &space.first, "b", sibling);
}

/// The second leader has taken over team a, whose worker is stopped.
fn assert_new_leader_keeps_the_team(space: &Workspace) {
    let team = &space.state()["teams"]["a"];
    let pane = &space.second.pane;
    assert_eq!(team["agents"]["worker"]["status"], "stopped");
    assert_eq!(team["leader_receiver"]["pane_id"], pane.as_str());
    let listed = space.listed_leaders("a");
    let again = space.run(&space.second, &["claim-leader"]).ok();
    let teams = space.state()["teams"].as_object().unwrap().len();
    assert!(
        team["status"] != "shutdown" && listed == [pane.as_str()] && teams == 1,
        "the leader that took over team a lost it; recorded team status: {}; \
         leaders listed for team a: {listed:?} (expected {pane}); \
         teams after claiming again: {teams} (expected 1)\nclaim: {}",
        team["status"],
        again.text
    );
}

#[test]
fn a_leader_that_takes_over_during_stop_keeps_the_team() {
    let space = Workspace::new();
    space.start_team(&space.first, "a").ok();
    let worker = space.worker_pid("a");

    let stop = space.begin_stop("a");
    wait_for("stop to begin", || {
        let log = fs::read_to_string(space.ws.join(".team/logs/events.jsonl")).ok()?;
        log.contains("\"lifecycle.shutdown.started\"").then_some(())
    });
    stop.signal(libc::SIGSTOP);
    let claim = &["claim-leader", "--team", "a", "--confirm"];
    let claim = space.run(&space.second, claim);
    stop.signal(libc::SIGCONT);
    let stop = stop.finish();
    claim.ok();

    // Already promised and kept: the stop reports the conflict and what it did.
    assert!(!alive(worker), "the worker was stopped: {}", stop.text);
    assert_eq!((stop.code, &stop.json["status"]), (1, &"partial".into()));
    assert!(
        stop.text
            .contains("shutdown receiver changed before release"),
        "{}",
        stop.text
    );
    assert_new_leader_keeps_the_team(&space);
}

#[test]
fn a_leader_that_takes_over_before_stopping_the_worker_keeps_the_team() {
    let space = Workspace::new();
    space.start_team(&space.first, "a").ok();
    let claim = &["claim-leader", "--team", "a", "--confirm"];
    space.run(&space.second, claim).ok();
    let stop = &["stop", "worker", "--team", "a"];
    space.run(&space.second, stop).ok();
    assert_new_leader_keeps_the_team(&space);
}

#[test]
fn an_uncontested_stop_records_the_team_as_stopped() {
    let space = Workspace::new();
    space.start_team(&space.first, "a").ok();
    let worker = space.worker_pid("a");
    space.run(&space.first, &["stop", "--team", "a"]).ok();
    let team = &space.state()["teams"]["a"];
    assert!(!alive(worker));
    assert_eq!(team["status"], "shutdown");
    assert_eq!(team["agents"]["worker"]["status"], "stopped");
    assert!(team["leader_receiver"].is_null());
}
