//! T6 Slice 2 — high-impact lifecycle E2E (DEV-PLAN `.team/artifacts/t6-slice2/DEV-PLAN.md` §7.4).
//!
//! Every case uses the real CLI, a real tmux server under a private TMUX_TMPDIR,
//! fake-provider workers, and a fixture caller pane that stands in for the leader
//! terminal. Assertions are public observables only: exit codes, JSON, files on
//! disk, live/dead PIDs and `events.jsonl` audit records.
//!
//! A `ps` wrapper sits first on the SUT's PATH. By default it forwards to the
//! real `ps`. A control file in the case root makes it fail the shutdown table
//! query (`fail-table`) or hang the parent-pair query (`hang-parents`).
//!
//! Cases:
//! - E1: full shutdown reaps the owned carrier trees and spares foreign processes, the caller pane and itself.
//! - E2: stop one seat → start it again (fresh birth) → scoped shutdown.
//! - E3: a running row whose pane_pid was reused by a live process that claims the workspace is never signalled.
//! - E4: legacy upgrade — read-only doctor, retiring status, idempotent repeat, PID-reuse metadata preserved.
//! - E5: shutdown retires a verified legacy writer with an audit before acting.
//! - E6: doctor orphan matrix (reused PID, provable orphan, foreign workspace).
//! - E7: probe failure — failed shutdown table ⇒ partial/os_probe with no signal; hung parent query ⇒ bounded doctor.
#![cfg(any(target_os = "macos", target_os = "linux"))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

#[allow(dead_code)]
#[path = "support/proc_guard.rs"]
mod proc_guard;

use proc_guard::FixtureGroup;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::BufRead;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(110);
static LIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

const FAKE_PS: &str = r#"#!/bin/sh
case "$*" in
  "-axo pid=,ppid=,pgid=,sess=,command=") [ -f "$T6S2_CASE/fail-table" ] && { echo "fixture ps failure" >&2; exit 23; } ;;
  "-axo pid=,ppid=") [ -f "$T6S2_CASE/hang-parents" ] && exec /bin/sleep 30 ;;
esac
exec "$T6S2_REAL_PS" "$@"
"#;

/// Kills every tmux server under the root (and any in-flight CLI carrying
/// `--workspace <root>`) when the lifeline closes, then removes the root.
const REAPER: &str = r#"trap '' INT HUP TERM; cat >/dev/null
for pass in 1 2; do
  /usr/bin/pkill -KILL -f -- "--workspace $1" >/dev/null 2>&1
  for s in "$1"/tt/tmux-*/* "$1"/c.sock; do [ -S "$s" ] && "$2" -S "$s" kill-server >/dev/null 2>&1; done
  sleep 0.3
done
[ -n "$3" ] || rm -rf "$1""#;

// ───────────────────────────── host helpers ─────────────────────────────

fn real_ps() -> PathBuf {
    ["/bin/ps", "/usr/bin/ps"].iter().map(PathBuf::from).find(|p| p.is_file()).expect("ps is required")
}

fn tmux_binary() -> PathBuf {
    std::env::var_os("CONTRACT_TMUX").map(PathBuf::from).unwrap_or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("tmux"))
            .find(|path| path.is_file())
            .expect("tmux is required")
    })
}

fn ps_pairs() -> Vec<(u32, u32)> {
    let out = Command::new(real_ps()).args(["-axo", "pid=,ppid="]).output().expect("host ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect()
}

/// Root plus all descendants from one host snapshot.
fn tree(root: u32, pairs: &[(u32, u32)]) -> BTreeSet<u32> {
    let mut out = BTreeSet::from([root]);
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, ppid) in pairs {
            if *ppid == parent && out.insert(*pid) {
                frontier.push(*pid);
            }
        }
    }
    out
}

fn pid_alive(pid: u32) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    Command::new(real_ps())
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .map(|out| {
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !stat.is_empty() && !stat.starts_with('Z')
        })
        .unwrap_or(true)
}

fn survivors_after(pids: &BTreeSet<u32>, within: Duration) -> Vec<u32> {
    let deadline = Instant::now() + within;
    loop {
        let alive: Vec<u32> = pids.iter().copied().filter(|pid| pid_alive(*pid)).collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn child_alive(child: &mut FixtureGroup) -> bool {
    matches!(child.try_wait(), Ok(None))
}

fn wait_child_exit(child: &mut FixtureGroup, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while child_alive(child) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

fn birth(pid: u32) -> Option<String> {
    team_agent_contract::host::process::process_birth_identity(pid).ok()
}

fn events(ws: &Path) -> Vec<Value> {
    std::fs::read_to_string(ws.join(".team/logs/events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// `(caller, targets)` of every PID-signal pre-call audit.
fn signal_audits(ws: &Path, caller: &str) -> Vec<BTreeSet<u32>> {
    events(ws)
        .into_iter()
        .filter(|event| event["event"] == "transport.pre_kill_audit" && event["caller"] == caller)
        .map(|event| {
            event["targets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|target| target.as_str().and_then(|t| t.parse().ok()).or_else(|| target.as_u64().map(|n| n as u32)))
                .collect()
        })
        .collect()
}

/// `team-agent stop --json` without an agent runs the team shutdown as its single
/// step; its receipt carries the shutdown fields (`status`, `phase`, residuals).
fn stop_receipt(envelope: Value) -> Value {
    envelope.pointer("/steps/0/receipt").cloned().unwrap_or(envelope)
}

fn text(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

fn run_bounded(mut command: Command, label: &str, limit: Duration) -> Output {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let child = command.spawn().unwrap();
    let pgid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(output) => output.unwrap(),
        Err(_) => {
            unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
            panic!("{label}: did not return within {limit:?}");
        }
    }
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

// ───────────────────────────── sandbox (doctor-only cases) ─────────────────────────────

struct Sandbox {
    _serial: std::sync::MutexGuard<'static, ()>,
    root: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let serial = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = scratch_root(label);
        for dir in ["tmp", "home", "tt", "bin", "fakeps"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        executable(&root.join("fakeps/ps"), FAKE_PS);
        Self { _serial: serial, root }
    }

    fn ephemeral(&self, tag: &str) -> PathBuf {
        let ws = self.root.join("tmp").join(format!("ta_doctor_comms_orphans-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
        ws.canonicalize().unwrap()
    }

    fn doctor(&self, ws: &Path, args: &[&str]) -> (Option<i32>, Value, String, Duration) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .arg("doctor")
            .arg("--workspace")
            .arg(ws)
            .args(args)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", format!("{}:/usr/bin:/bin", self.root.join("fakeps").display()))
            .env("LANG", "C")
            .env("TMPDIR", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tt"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("T6S2_CASE", &self.root)
            .env("T6S2_REAL_PS", real_ps())
            .current_dir(ws);
        let started = Instant::now();
        let output = run_bounded(command, "doctor", Duration::from_secs(60));
        let elapsed = started.elapsed();
        let value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        (output.status.code(), value, text(&output), elapsed)
    }

    fn impostor(&self, ws: &Path) -> FixtureGroup {
        impostor_cat(&self.root, ws)
    }

    fn innocent(&self) -> FixtureGroup {
        FixtureGroup::spawn(Command::new("sleep").arg0(self.root.join("innocent")).arg("100"), &self.root, TTL)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn scratch_root(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = if Path::new("/private/tmp").is_dir() { "/private/tmp" } else { "/tmp" };
    let root = PathBuf::from(base).join(format!(
        "ta-t6e-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

/// Live `cat` whose argv proves `<marker>/bin/team-agent coordinator --workspace <ws>`.
/// `--` stops GNU getopt from permuting `--workspace` into an option on Linux.
fn impostor_cat(marker: &Path, ws: &Path) -> FixtureGroup {
    FixtureGroup::spawn(
        Command::new("cat")
            .arg0(marker.join("bin/team-agent"))
            .args(["--", "-", "coordinator", "--workspace"])
            .arg(ws)
            .stdout(Stdio::null()),
        marker,
        TTL,
    )
}

/// The child reports its own PID, then execs `sleep` under that PID. bash waits on
/// it, and it stays in the fixture's process group, which `FixtureGroup` reaps.
const CHILD_SCRIPT: &str = "sh -c 'echo $$; exec sleep 100' & wait $!";

/// Legacy coordinator impostor with a forked non-coordinator `sleep` child.
fn impostor_with_child(marker: &Path, ws: &Path) -> (FixtureGroup, u32) {
    let mut group = FixtureGroup::spawn(
        Command::new("/bin/bash")
            .arg0(marker.join("bin/team-agent"))
            .args(["-c", CHILD_SCRIPT, "coordinator", "--workspace"])
            .arg(ws)
            .stdout(Stdio::piped()),
        marker,
        TTL,
    );
    let mut line = String::new();
    std::io::BufReader::new(group.stdout.take().unwrap()).read_line(&mut line).unwrap();
    (group, line.trim().parse().unwrap())
}

fn record_legacy_metadata(ws: &Path, pid: u32) {
    let scope = team_agent::coordinator::WorkspacePath::new(ws.to_path_buf());
    team_agent::coordinator::write_coordinator_metadata(
        &scope,
        team_agent::coordinator::Pid::new(pid),
        team_agent::coordinator::MetadataSource::Boot,
    )
    .unwrap();
    std::fs::write(team_agent::coordinator::coordinator_pid_path(&scope), pid.to_string()).unwrap();
}

// ───────────────────────────── real fake-provider team ─────────────────────────────

struct Team {
    reaper: Option<Child>,
    _serial: std::sync::MutexGuard<'static, ()>,
    root: PathBuf,
    home: PathBuf,
    tmux_tmpdir: PathBuf,
    name: String,
    tmux: PathBuf,
    caller_socket: PathBuf,
    caller_pane: String,
    path_env: String,
}

impl Team {
    fn new(label: &str, agents: &[&str]) -> Self {
        let serial = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = scratch_root(label);
        let home = root.join("home");
        let tmux_tmpdir = root.join("tt");
        for dir in [&home, &tmux_tmpdir, &root.join("fakeps"), &root.join("stub"), &root.join("bin")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        executable(&root.join("fakeps/ps"), FAKE_PS);
        let name = format!("t6{}", label.chars().filter(char::is_ascii_alphanumeric).take(8).collect::<String>());
        let spec = root.join("spec");
        std::fs::create_dir_all(spec.join("agents")).unwrap();
        std::fs::write(
            spec.join("TEAM.md"),
            format!("---\nname: {name}\nobjective: t6 slice2 lifecycle e2e\nprovider: fake\ndisplay_backend: none\n---\nTeam.\n"),
        )
        .unwrap();
        for id in agents {
            std::fs::write(
                spec.join(format!("agents/{id}.md")),
                format!(
                    "---\nname: {id}\nrole: fake {id}\nprovider: fake\nmodel: fake\nauth_mode: subscription\n\
                     dangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\nFake {id}.\n"
                ),
            )
            .unwrap();
        }
        for provider in ["pi", "claude", "codex"] {
            executable(
                &root.join("stub").join(provider),
                &format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 0.70.0; exit 0; fi\necho \"t6s2 stub {provider} must not launch: $*\" >&2\nexit 3\n"),
            );
        }
        let tmux = tmux_binary();
        let keep = if std::env::var_os("TEAM_AGENT_KEEP_TEST_TMP").is_some() { "keep" } else { "" };
        let reaper = Command::new("/bin/sh")
            .arg("-c")
            .arg(REAPER)
            .arg("t6s2-reaper")
            .arg(&root)
            .arg(&tmux)
            .arg(keep)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let caller_socket = root.join("c.sock");
        let created = Command::new(&tmux)
            .args(["-u", "-S"])
            .arg(&caller_socket)
            .args(["-f", "/dev/null", "new-session", "-d", "-s", "fixture-caller", "-c"])
            .arg(&home)
            .args(["-P", "-F", "#{pane_id}", "exec sleep 120"])
            .env("HOME", &home)
            .env("TMUX_TMPDIR", &tmux_tmpdir)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .unwrap();
        assert!(created.status.success(), "fixture caller failed: {}", text(&created));
        let caller_pane = String::from_utf8(created.stdout).unwrap().trim().to_string();
        let path_env = format!(
            "{}:{}:{}:/usr/bin:/bin",
            root.join("fakeps").display(),
            root.join("stub").display(),
            tmux.parent().unwrap().display()
        );
        let team = Self { reaper: Some(reaper), _serial: serial, root, home, tmux_tmpdir, name, tmux, caller_socket, caller_pane, path_env };
        let (code, value) = team.json(&["start", "--from", spec.to_str().unwrap(), "--json"]);
        assert!(code == Some(0) && value["ok"] == true, "fixture: fake team start must succeed: {value}");
        team.wait_running(agents);
        team
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .args(args)
            .arg("--workspace")
            .arg(&self.root)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", &self.path_env)
            .env("TERM", "xterm-256color")
            .env("LANG", "C")
            .env("TMUX_TMPDIR", &self.tmux_tmpdir)
            .env("TMUX", format!("{},0,0", self.caller_socket.display()))
            .env("TMUX_PANE", &self.caller_pane)
            .env("TEAM_AGENT_LEADER_PROVIDER", "fake")
            .env("T6S2_CASE", &self.root)
            .env("T6S2_REAL_PS", real_ps());
        command
    }

    fn json(&self, args: &[&str]) -> (Option<i32>, Value) {
        let label = format!("{args:?}");
        let output = run_bounded(self.command(args), &label, Duration::from_secs(60));
        let body = text(&output);
        assert!(
            output.status.code().is_some() && output.status.code() != Some(101) && !body.contains("panicked at"),
            "{label}: CLI crashed ({:?}): {body}",
            output.status.code()
        );
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{label}: no JSON: {body}"));
        (output.status.code(), value)
    }

    fn state_path(&self) -> PathBuf {
        self.root.join(".team/runtime/state.json")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.state_path()).unwrap()).unwrap()
    }

    fn row(&self, agent: &str) -> Value {
        let state = self.state();
        state
            .pointer(&format!("/teams/{}/agents/{agent}", self.name))
            .or_else(|| state.pointer(&format!("/agents/{agent}")))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn pane_pid(&self, agent: &str) -> u32 {
        let row = self.row(agent);
        row["pane_pid"].as_u64().map(|pid| pid as u32).unwrap_or_else(|| panic!("{agent} has no pane_pid: {row}"))
    }

    fn patch_row(&self, agent: &str, patch: impl Fn(&mut serde_json::Map<String, Value>)) {
        let mut state = self.state();
        let mut patched = 0;
        if state.get("team_key").and_then(Value::as_str) == Some(self.name.as_str()) {
            if let Some(row) = state.pointer_mut(&format!("/agents/{agent}")).and_then(Value::as_object_mut) {
                patch(row);
                patched += 1;
            }
        }
        if let Some(row) = state.pointer_mut(&format!("/teams/{}/agents/{agent}", self.name)).and_then(Value::as_object_mut) {
            patch(row);
            patched += 1;
        }
        assert!(patched > 0, "fixture row {agent} not found");
        let tmp = self.state_path().with_extension("json.fixture-tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        std::fs::rename(&tmp, self.state_path()).unwrap();
    }

    fn status(&self) -> std::collections::BTreeMap<String, String> {
        let (_, value) = self.json(&["status", "--json"]);
        value["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|node| {
                (
                    node["name"].as_str().unwrap_or_default().to_string(),
                    node["runtime_status"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    fn wait_running(&self, agents: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = self.status();
            if agents.iter().all(|a| status.get(*a).map(String::as_str) == Some("running")) {
                return;
            }
            assert!(Instant::now() < deadline, "agents {agents:?} never reached running: {status:?}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Carrier trees of the given seats from one host snapshot.
    fn carrier_trees(&self, agents: &[&str]) -> BTreeSet<u32> {
        let pairs = ps_pairs();
        agents.iter().flat_map(|agent| tree(self.pane_pid(agent), &pairs)).collect()
    }

    fn caller_pane_alive(&self) -> bool {
        Command::new(&self.tmux)
            .arg("-S")
            .arg(&self.caller_socket)
            .args(["list-panes", "-a", "-F", "#{pane_id}"])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).lines().any(|pane| pane == self.caller_pane))
    }

    /// Not a carrier descendant, yet its argv names this workspace.
    fn foreign_workspace_process(&self, tag: &str) -> FixtureGroup {
        FixtureGroup::spawn(
            Command::new("cat").arg0(self.root.join(format!("bin/foreign-{tag}"))).args(["--", "-", "--workspace"]).arg(&self.root).stdout(Stdio::null()),
            &self.root,
            TTL,
        )
    }
}

impl Drop for Team {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.root.join("fail-table"));
        let _ = std::fs::remove_file(self.root.join("hang-parents"));
        let _ = run_bounded(self.command(&["stop", "--json"]), "teardown shutdown", Duration::from_secs(60));
        let _ = Command::new(&self.tmux).arg("-S").arg(&self.caller_socket).arg("kill-server").output();
        if let Some(mut reaper) = self.reaper.take() {
            drop(reaper.stdin.take());
            let _ = reaper.wait();
        }
    }
}

// ───────────────────────────── E1–E3 shutdown / restart / reuse ─────────────────────────────

#[test]
fn e1_shutdown_reaps_owned_carrier_trees_and_spares_foreign_processes() {
    let team = Team::new("e1", &["w1", "w2"]);
    let trees = team.carrier_trees(&["w1", "w2"]);
    assert!(trees.len() >= 2, "fixture: expected live carrier trees, got {trees:?}");
    let mut foreign = team.foreign_workspace_process("e1");
    let foreign_pid = foreign.id();

    let (code, out) = team.json(&["stop", "--json"]);
    let out = stop_receipt(out);
    assert!(code == Some(0) && out["ok"] == true && out["status"] == "ok", "stop must close the owned team: {out}");
    let survivors = survivors_after(&trees, Duration::from_secs(3));
    assert!(survivors.is_empty(), "owned carrier-tree processes survived shutdown: {survivors:?} (tree {trees:?}) out={out}");
    assert!(child_alive(&mut foreign), "a same-workspace process outside every carrier tree must survive: pid {foreign_pid}");
    assert!(team.caller_pane_alive(), "the caller (leader stand-in) pane must survive shutdown");
    for targets in signal_audits(&team.root, "shutdown.process_tree") {
        assert!(targets.is_subset(&trees) && !targets.contains(&foreign_pid), "audit targets {targets:?} ⊄ owned trees {trees:?}");
    }

    let (code, again) = team.json(&["stop", "--json"]);
    assert!(code == Some(0) && again["ok"] == true, "second shutdown is idempotent: {again}");
    assert!(child_alive(&mut foreign), "idempotent shutdown still spares the foreign process");
}

#[test]
fn e2_single_seat_stop_restart_then_scoped_shutdown() {
    let team = Team::new("e2", &["w1", "w2"]);
    let old_w1 = team.carrier_trees(&["w1"]);
    let w2_tree = team.carrier_trees(&["w2"]);

    let (code, stopped) = team.json(&["stop", "w1", "--json"]);
    assert!(code == Some(0) && stopped["ok"] == true, "stop w1: {stopped}");
    let survivors = survivors_after(&old_w1, Duration::from_secs(3));
    assert!(survivors.is_empty(), "stopping w1 must end its carrier tree: {survivors:?}");
    let w2_alive: Vec<u32> = w2_tree.iter().copied().filter(|pid| pid_alive(*pid)).collect();
    assert_eq!(w2_alive.len(), w2_tree.len(), "stopping w1 must not touch w2's tree {w2_tree:?}");
    assert_eq!(team.row("w1")["status"], "stopped");

    let (code, started) = team.json(&["start", "w1", "--json"]);
    assert!(code == Some(0) && started["ok"] == true, "start w1: {started}");
    team.wait_running(&["w1"]);
    let new_pid = team.pane_pid("w1");
    assert!(!old_w1.contains(&new_pid), "restarted seat records a new carrier");
    assert_eq!(
        team.row("w1")["pane_birth_identity"].as_str().map(str::to_string),
        birth(new_pid),
        "the restarted carrier's birth identity is persisted beside pane_pid"
    );
    let trees = team.carrier_trees(&["w1", "w2"]);

    let name = team.name.clone();
    let (code, out) = team.json(&["stop", "--team", &name, "--json"]);
    assert!(code == Some(0) && out["ok"] == true, "scoped shutdown of the only team: {out}");
    let survivors = survivors_after(&trees, Duration::from_secs(3));
    assert!(survivors.is_empty(), "scoped shutdown leaves no owned carrier process: {survivors:?}");
    for targets in signal_audits(&team.root, "shutdown.process_tree") {
        assert!(targets.is_disjoint(&old_w1) || old_w1.iter().all(|pid| !pid_alive(*pid)), "stale w1 pids re-targeted: {targets:?}");
        assert!(targets.is_subset(&trees.union(&old_w1).copied().collect()), "audit targets {targets:?} outside owned trees");
    }
    assert!(team.caller_pane_alive());
}

#[test]
fn e3_reused_pid_on_a_running_row_is_never_signalled() {
    let team = Team::new("e3", &["w1", "w2"]);
    // Adversarial occupant: its argv even names this workspace, so only the
    // birth fence distinguishes it from the recorded carrier.
    let mut sentinel = team.foreign_workspace_process("e3-sentinel");
    let pid = sentinel.id();
    let actual = birth(pid).expect("sentinel birth identity");
    let foreign_birth = format!("{actual}0");
    team.patch_row("w2", |row| {
        row.insert("pane_pid".into(), Value::from(pid));
        row.insert("pane_birth_identity".into(), Value::from(foreign_birth.clone()));
    });

    let (_code, out) = team.json(&["stop", "--json"]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(child_alive(&mut sentinel), "a live process that reused the recorded pane_pid must never be signalled: out={out}");
    for targets in signal_audits(&team.root, "shutdown.process_tree") {
        assert!(!targets.contains(&pid), "the reused pid {pid} became an audit/signal target: {targets:?}");
    }
    assert!(team.caller_pane_alive());
}

// ───────────────────────────── E4–E5 legacy coordinator upgrade ─────────────────────────────

#[test]
fn e4_legacy_upgrade_doctor_is_read_only_and_status_retires_once() {
    let team = Team::new("e4", &["w1"]);
    let (mut impostor, child) = impostor_with_child(&team.root, &team.root);
    let pid = impostor.id();
    record_legacy_metadata(&team.root, pid);
    let pid_file = team.root.join(".team/runtime/coordinator.pid");
    let meta_file = team.root.join(".team/runtime/coordinator.json");

    let (_, doctor) = team.json(&["doctor", "--json"]);
    assert!(child_alive(&mut impostor), "default doctor is read-only and must not retire the legacy writer: {doctor}");
    assert!(pid_file.exists() && meta_file.exists(), "default doctor never edits legacy metadata");
    assert!(signal_audits(&team.root, "coordinator.retire").is_empty());

    let (code, status) = team.json(&["status", "--json"]);
    assert!(code == Some(0), "status: {status}");
    assert!(wait_child_exit(&mut impostor, Duration::from_secs(2)), "status retires a verified legacy writer: {status}");
    assert!(pid_alive(child), "the writer's non-coordinator child has no ownership proof and survives");
    assert!(!pid_file.exists() && !meta_file.exists(), "retirement removes the legacy pid/meta files");
    let audits = signal_audits(&team.root, "coordinator.retire");
    assert!(audits.iter().any(|targets| targets.contains(&pid)), "D2: retirement audits pid {pid} before signalling: {audits:?}");
    assert!(audits.iter().all(|targets| !targets.contains(&child)), "the unproven child is never a target: {audits:?}");

    let (code, again) = team.json(&["status", "--json"]);
    assert!(code == Some(0), "repeat status: {again}");
    assert_eq!(signal_audits(&team.root, "coordinator.retire").len(), audits.len(), "repeat status retires nothing new");
    unsafe { libc::kill(child as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn e4b_status_preserves_pid_reuse_legacy_metadata_and_never_signals() {
    let team = Team::new("e4b", &["w1"]);
    let mut innocent = FixtureGroup::spawn(Command::new("sleep").arg0(team.root.join("innocent")).arg("100"), &team.root, TTL);
    let pid = innocent.id();
    record_legacy_metadata(&team.root, pid);
    let pid_file = team.root.join(".team/runtime/coordinator.pid");
    let meta_file = team.root.join(".team/runtime/coordinator.json");
    let before = (std::fs::read(&pid_file).unwrap(), std::fs::read(&meta_file).unwrap());

    let (code, status) = team.json(&["status", "--json"]);
    assert!(code == Some(0), "PID-reuse legacy metadata is non-blocking for status: {status}");
    assert!(child_alive(&mut innocent), "status never signals a NotOwned legacy pid");
    assert_eq!((std::fs::read(&pid_file).unwrap(), std::fs::read(&meta_file).unwrap()), before, "status never edits stale legacy metadata");
    assert!(signal_audits(&team.root, "coordinator.retire").iter().all(|targets| !targets.contains(&pid)));
}

#[test]
fn e5_shutdown_retires_a_verified_legacy_writer_before_acting() {
    let team = Team::new("e5", &["w1"]);
    let (mut impostor, child) = impostor_with_child(&team.root, &team.root);
    let pid = impostor.id();
    record_legacy_metadata(&team.root, pid);
    let trees = team.carrier_trees(&["w1"]);

    let name = team.name.clone();
    let (code, out) = team.json(&["stop", "--team", &name, "--json"]);
    assert!(code == Some(0) && out["ok"] == true, "shutdown with a verified legacy writer present: {out}");
    assert!(wait_child_exit(&mut impostor, Duration::from_secs(2)), "shutdown retires the verified legacy writer: {out}");
    assert!(pid_alive(child), "the writer's unproven child survives");
    let audits = signal_audits(&team.root, "coordinator.retire");
    assert!(audits.iter().any(|targets| targets.contains(&pid)), "D2: retirement is audited before signalling: {audits:?}");
    assert!(survivors_after(&trees, Duration::from_secs(3)).is_empty(), "the team itself is still shut down");
    unsafe { libc::kill(child as libc::pid_t, libc::SIGKILL) };
}

// ───────────────────────────── E6 doctor orphan matrix ─────────────────────────────

#[test]
fn e6_doctor_orphan_matrix_kills_only_provable_orphans() {
    let sandbox = Sandbox::new("e6");
    let ws = sandbox.ephemeral("e6");
    let foreign_ws = sandbox.ephemeral("e6-foreign");
    let mut innocent = sandbox.innocent();
    let innocent_pid = innocent.id();
    std::fs::write(ws.join(".team/runtime/coordinator.pid"), innocent_pid.to_string()).unwrap();
    let mut orphan = sandbox.impostor(&ws);
    let orphan_pid = orphan.id();
    let mut foreign = sandbox.impostor(&foreign_ws);
    let foreign_pid = foreign.id();

    let (_code, out, body, _) = sandbox.doctor(&ws, &["--gate", "orphans", "--fix", "--confirm", "--json"]);
    let row = |key: &str, pid: u32| out[key].as_array().into_iter().flatten().find(|r| r["pid"].as_u64() == Some(u64::from(pid))).cloned();
    assert!(wait_child_exit(&mut orphan, Duration::from_secs(2)), "provable orphan {orphan_pid} must be killed: {body}");
    assert!(row("killed", orphan_pid).is_some(), "provable orphan reported killed: {body}");
    let audits = signal_audits(&ws, "doctor.orphans.pid");
    assert!(audits.iter().any(|t| t.contains(&orphan_pid)), "D1: provable orphan audited before signalling: {audits:?}");
    assert!(child_alive(&mut innocent), "reused coordinator.pid {innocent_pid} must never be killed: {body}");
    assert!(row("failed", innocent_pid).is_some_and(|r| r["action"] == "skipped"), "reused pid reported skipped: {body}");
    assert!(child_alive(&mut foreign), "foreign-workspace coordinator must never be killed: {body}");
    assert!(row("ignored_foreign", foreign_pid).is_some_and(|r| r["action"] == "none"), "foreign row ignored: {body}");
    assert!(audits.iter().all(|t| !t.contains(&innocent_pid) && !t.contains(&foreign_pid)), "{audits:?}");
    assert_eq!(out["status"], "failed", "the unresolved reused-pid row keeps the gate failed: {body}");
}

// ───────────────────────────── E7 probe failure ─────────────────────────────

#[test]
fn e7a_failed_shutdown_table_degrades_without_signalling() {
    let team = Team::new("e7a", &["w1"]);
    std::fs::write(team.root.join("fail-table"), "").unwrap();
    let (_code, out) = team.json(&["stop", "--json"]);
    let out = stop_receipt(out);
    assert_eq!(out["status"], "partial", "a failed process-table probe is partial, never a clean empty table: {out}");
    assert_eq!(out["phase"], "os_probe", "{out}");
    assert_eq!(out["ok"], false, "{out}");
    assert!(signal_audits(&team.root, "shutdown.process_tree").is_empty(), "no PID signal may derive from a failed table");
    let failed_probe = events(&team.root).into_iter().any(|e| e["event"] == "shutdown.process_probe_failed" && e["probe"] == "ps_table");
    assert!(failed_probe, "the failed probe is recorded as shutdown.process_probe_failed{{probe:ps_table}}");
}

#[test]
fn e7b_hung_parent_query_keeps_doctor_cleanup_bounded() {
    let sandbox = Sandbox::new("e7b");
    std::fs::write(sandbox.root.join("hang-parents"), "").unwrap();
    let ws = sandbox.ephemeral("e7b");
    let mut orphan = sandbox.impostor(&ws);
    let pid = orphan.id();
    std::fs::write(ws.join(".team/runtime/coordinator.pid"), pid.to_string()).unwrap();
    let (_code, out, body, elapsed) = sandbox.doctor(&ws, &["--gate", "orphans", "--fix", "--confirm", "--json"]);
    assert!(elapsed < Duration::from_secs(15), "a hung `ps -axo pid=,ppid=` must be bounded (took {elapsed:?}): {body}");
    assert!(wait_child_exit(&mut orphan, Duration::from_secs(2)), "the provable root is still reaped without a tree: {body}");
    assert!(out["killed"].as_array().into_iter().flatten().any(|r| r["pid"].as_u64() == Some(u64::from(pid))), "{body}");
}
