//! `stop` stops the target but reports failure: frozen RED suite (stage1-test-opus).
//!
//! Field incident (Aaron workspace, 2026-11-30T01:04Z, binary 4b6c10b3).
//! - The leader ran `team-agent stop reconstructor --team aaron-reconstruct`:
//!   exit 1, "cannot retire pane %10: protected carrier; pid=443; ... live process birth is unreadable".
//! - It then ran `team-agent stop --team aaron-reconstruct`. That killed the team session and
//!   stopped the seat, with every residual list empty, yet it reported `status: partial`,
//!   `ok: false`, exit 1 (`unverified carrier identity: pid=443 ...`).
//! - Because the stop counted as not clean, the team was never marked shutdown, its registry
//!   receipt stayed, and `team-agent leaders` kept listing it LIVE.
//!
//! The source of pid 443:
//! - It came from a DIFFERENT, long-shutdown team's agent row (spawned 2026-09-24).
//! - The host rebooted on 2026-11-10, and 443 now belongs to root's `socketfilterfw`.
//! - On macOS `proc_pidinfo` of a root-owned pid fails with EPERM, so that process's birth and
//!   parent are unreadable.
//!
//! Root-cause chain (origin/main 4b6c10b3):
//! - (1) Workspace-wide carrier evidence (`protected_roots`) decides a scoped stop.
//! - (2) The "host booted after the recorded spawn -> reused" proof only runs when the live
//!   birth is readable.
//! - (3) Unreadable ancestry is treated as relatedness.
//! - (4) The result is a false `partial` that skips the clean-stop consequences.
//!
//!   S1a incident replica: a foreign shutdown team row names a live root daemon pid,
//!       spawned before boot -> seat stop and team stop of the target succeed and complete.
//!   S1b scope: the same with a post-boot spawn, so the foreign carrier is genuinely
//!       unverifiable even after the reuse fix. A foreign row never fails the target stop.
//!   S2  (macOS) the target's own stopped seat row names a root daemon pid spawned before
//!       boot -> classified reused. Stop is an already_stopped no-op, start works, and team
//!       stop succeeds.
//!   S3  GUARD (green on base): the target's own running seat names a test-owned live pid
//!       with an unreadable recorded birth. That pid is never signalled, and neither seat stop
//!       nor team stop reports a clean success.
//!   S4a envelope on the clean path: ok/exit 0, no `configuration_note`, `current_state` not
//!       "unknown", and `killed_sessions` consistent with `session_killed`.
//!   S4b the same envelope rules in the S1b foreign-row scenario.
//!
//! Fixture: the frozen team_stop_clean_path_red lifetime machinery, unchanged in substance:
//! - its own TMUX_TMPDIR and a stdin-lifeline reaper;
//! - bounded CLI calls;
//! - a fixture caller pane;
//! - seats direct-started as `claude` from a long-lived PATH stub, which is what reaches the
//!   clean-shutdown branch.
//!
//! The foreign team is seeded into the fixture's OWN state.json (never a real workspace).
//! The root daemon pid is only read, never signalled. Assertions prescribe observable outcomes
//! only: exit code, receipt fields, panes, persisted status, registry files and `leaders`.
#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use serde_json::Value;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IDENTITY_REFUSALS: &[&str] = &["unknown physical identity", "ownership/liveness is unverified"];
const TERMINAL_TEAM_STATUSES: &[&str] = &["shutdown", "stopped", "archived", "terminal", "down"];
const FOREIGN_TEAM: &str = "oldforeign";
/// Same-boot spawn age for the scope-only variant (S1b): far outside the 120 s spawn
/// window, after the host boot, and after any root daemon's birth.
const POST_BOOT_AGE_SECS: i64 = 300;
const STUB_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.322 (Claude Code)'; exit 0; fi
exec /usr/bin/perl -e 'exec {"/bin/sleep"} "claude", "110"'
"#;

fn identity_refusal(value: &Value) -> bool {
    let body = value.to_string();
    IDENTITY_REFUSALS.iter().any(|needle| body.contains(needle))
}

// ───────────────────────────── host facts ─────────────────────────────

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn boot_secs() -> i64 {
    if cfg!(target_os = "macos") {
        let out = Command::new("/usr/sbin/sysctl").args(["-n", "kern.boottime"]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        text.split("sec =")
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .and_then(|n| n.trim().parse::<i64>().ok())
            .unwrap_or_else(|| panic!("cannot parse kern.boottime: {text}"))
    } else {
        let stat = std::fs::read_to_string("/proc/stat").unwrap();
        stat.lines()
            .find_map(|line| line.strip_prefix("btime ").and_then(|n| n.trim().parse().ok()))
            .expect("btime in /proc/stat")
    }
}

fn rfc3339(epoch_secs: f64) -> String {
    let micros = (epoch_secs * 1_000_000.0) as i64;
    chrono::DateTime::<chrono::Utc>::from_timestamp_micros(micros)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

fn lstart(pid: u32) -> Option<String> {
    let out = Command::new("/bin/ps").args(["-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn children_of(pid: u32) -> Vec<u32> {
    let out = Command::new("/bin/ps").args(["-axo", "pid=,ppid="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let child: u32 = fields.next()?.parse().ok()?;
            let parent: u32 = fields.next()?.parse().ok()?;
            (parent == pid).then_some(child)
        })
        .collect()
}

/// Exactly what `team_agent_contract::host::process::process_birth_identity` reads.
#[cfg(target_os = "macos")]
fn birth_token(pid: u32) -> Option<String> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size)
    };
    (read == size).then(|| format!("macos:{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(not(target_os = "macos"))]
fn birth_token(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = stat[stat.rfind(')')? + 1..].split_whitespace().nth(19)?.to_string();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("linux:{}:{ticks}", boot.trim()))
}

/// A long-lived root-owned daemon, like the field's `socketfilterfw`. It is only ever read.
/// On macOS the chosen pid's birth must be unreadable to this user (the field condition).
/// Elsewhere any root daemon pid > 2 born at boot will do.
fn root_daemon_pid() -> u32 {
    let out = Command::new("/bin/ps").args(["-axo", "pid=,uid="]).output().unwrap();
    let mut candidates: Vec<u32> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next()?.parse().ok()?;
            let uid: u32 = fields.next()?.parse().ok()?;
            (uid == 0 && pid > 2).then_some(pid)
        })
        .collect();
    candidates.sort_unstable();
    candidates
        .into_iter()
        .find(|pid| lstart(*pid).is_some() && (cfg!(not(target_os = "macos")) || birth_token(*pid).is_none()))
        .expect("precondition: a live root-owned daemon (macOS: with a birth unreadable to this user)")
}

fn require_uptime(min_secs: i64) {
    let uptime = now_secs() as i64 - boot_secs();
    assert!(uptime > min_secs, "precondition: host uptime {uptime}s must exceed {min_secs}s");
}

// ───────────────────────────── sentinel ─────────────────────────────

/// A live, test-owned process tree in its own process group (stdin lifeline + 100 s alarm).
struct Sentinel {
    child: Child,
    root_pid: u32,
    root_birth: String,
    leaf_pid: u32,
    leaf_birth: String,
    born_after: f64,
}

impl Sentinel {
    fn spawn(workspace: &Path) -> Self {
        let born_after = now_secs();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(r#"/usr/bin/perl -e 'alarm 100; <STDIN>' sff-sentinel --workspace "$1"; exit 0"#)
            .arg("sff-sentinel-root")
            .arg(workspace)
            .current_dir(workspace)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let child = command.spawn().unwrap();
        let root_pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let leaf_pid = loop {
            if let Some(&leaf) = children_of(root_pid).first() {
                break leaf;
            }
            assert!(Instant::now() < deadline, "sentinel child never appeared");
            std::thread::sleep(Duration::from_millis(50));
        };
        let root_birth = lstart(root_pid).expect("sentinel root start time");
        let leaf_birth = lstart(leaf_pid).expect("sentinel leaf start time");
        Self { child, root_pid, root_birth, leaf_pid, leaf_birth, born_after }
    }

    fn intact(&self) -> bool {
        lstart(self.root_pid).as_deref() == Some(self.root_birth.as_str())
            && lstart(self.leaf_pid).as_deref() == Some(self.leaf_birth.as_str())
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        unsafe {
            libc::killpg(self.root_pid as libc::pid_t, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

// ───────────────────────────── fixture ─────────────────────────────

fn scratch_root(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = if Path::new("/private/tmp").is_dir() { "/private/tmp" } else { "/tmp" };
    let root = PathBuf::from(base).join(format!(
        "ta-sff-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("tt")).unwrap();
    root.canonicalize().unwrap()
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
            unsafe {
                libc::killpg(pgid as libc::pid_t, libc::SIGKILL);
            }
            panic!("{label}: did not return within {limit:?}");
        }
    }
}

fn tmux_binary() -> PathBuf {
    std::env::var_os("CONTRACT_TMUX").map(PathBuf::from).unwrap_or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("tmux"))
            .find(|path| path.is_file())
            .expect("tmux is required")
    })
}

static LIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Own-group reaper on a stdin lifeline (same as team_stop_clean_path_red).
const REAPER: &str = r#"trap '' INT HUP TERM; cat >/dev/null
M="--workspace $1"; export M
for pass in 1 2 3; do
  for p in $(/bin/ps -axww -o pid=,command= | /usr/bin/awk 'index($0 " ", ENVIRON["M"] " ") {print $1}'); do kill -KILL "$p" 2>/dev/null; done
  for s in "$1"/tt/tmux-*/* "$1"/c.sock; do [ -S "$s" ] && "$2" -S "$s" kill-server >/dev/null 2>&1; done
  sleep 0.3
done
[ -n "$3" ] || rm -rf "$1""#;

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
    fn new(label: &str, seats: &[&str]) -> Self {
        let serial = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = scratch_root(label);
        let home = root.join("home");
        let tmux_tmpdir = root.join("tt");
        let name = format!("sf{}", label.chars().filter(char::is_ascii_alphanumeric).take(8).collect::<String>());
        let stub = root.join("stub");
        std::fs::create_dir_all(&stub).unwrap();
        for provider in ["pi", "codex"] {
            std::fs::write(
                stub.join(provider),
                format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 0.70.0; exit 0; fi\necho \"sff stub {provider} must not launch: $*\" >&2\nexit 3\n"),
            )
            .unwrap();
        }
        std::fs::write(stub.join("claude"), STUB_CLAUDE).unwrap();
        for provider in ["pi", "codex", "claude"] {
            std::fs::set_permissions(stub.join(provider), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let tmux = tmux_binary();
        let keep = if std::env::var_os("TEAM_AGENT_KEEP_TEST_TMP").is_some() { "keep" } else { "" };
        let reaper = Command::new("/bin/sh")
            .arg("-c")
            .arg(REAPER)
            .arg("sff-reaper")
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
        let path_env = format!("{}:{}:/usr/bin:/bin", stub.display(), tmux.parent().unwrap().display());
        let team = Self { reaper: Some(reaper), _serial: serial, root, home, tmux_tmpdir, name, tmux, caller_socket, caller_pane, path_env };
        for seat in seats {
            let (code, value) = team.json(&[
                "start", seat, "--provider", "claude", "--model", "claude-haiku-5-5", "--team", &team.name, "--json",
            ]);
            assert!(code == Some(0) && value["ok"] == true, "fixture: direct start {seat} must succeed: {value}");
        }
        team.wait_running(seats);
        assert!(team.panes().len() >= seats.len(), "fixture: every stub seat needs a live pane: {:?}", team.panes());
        assert!(
            !team.registry_receipts().is_empty(),
            "fixture: the started team must have a host registry receipt under the hermetic HOME"
        );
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
            .env("TMUX_TMPDIR", &self.tmux_tmpdir)
            .env("TMUX", format!("{},0,0", self.caller_socket.display()))
            .env("TMUX_PANE", &self.caller_pane)
            .env("TEAM_AGENT_LEADER_PROVIDER", "fake");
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

    fn write_state(&self, state: &Value) {
        let tmp = self.state_path().with_extension("json.fixture-tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(state).unwrap()).unwrap();
        std::fs::rename(&tmp, self.state_path()).unwrap();
    }

    fn row(&self, agent: &str) -> Value {
        let state = self.state();
        state
            .pointer(&format!("/teams/{}/agents/{agent}", self.name))
            .or_else(|| state.pointer(&format!("/agents/{agent}")))
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// Rewrite the fixture's OWN persisted row(s) for `agent` (root projection and `teams.<name>`).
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
        assert!(patched > 0, "fixture row {agent} not found in {}", self.state_path().display());
        self.write_state(&state);
    }

    /// Seed a long-retired sibling team, as earlier runs leave behind: team status
    /// `shutdown`, one stopped legacy row (no birth identity) whose `pane_pid` now names
    /// `pid`, recorded at `spawned_at`, on the same per-workspace tmux endpoint.
    fn seed_foreign_shutdown_team(&self, pid: u32, spawned_at: f64) {
        let mut state = self.state();
        let socket = state
            .pointer(&format!("/teams/{}/tmux_socket", self.name))
            .cloned()
            .unwrap_or(Value::Null);
        state["teams"][FOREIGN_TEAM] = serde_json::json!({
            "team_key": FOREIGN_TEAM,
            "status": "shutdown",
            "session_name": format!("team-{FOREIGN_TEAM}"),
            "tmux_socket": socket,
            "agents": {
                "triage_evaluator": {
                    "status": "stopped",
                    "provider": "pi",
                    "pane_id": "%55",
                    "pane_pid": pid,
                    "spawned_at": rfc3339(spawned_at),
                    "pane_birth_identity": null,
                    "window": "triage_evaluator"
                }
            }
        });
        self.write_state(&state);
    }

    fn status(&self) -> std::collections::BTreeMap<String, String> {
        let (_, value) = self.json(&["status", "--team", &self.name, "--json"]);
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

    fn team_socket(&self) -> Option<PathBuf> {
        let state = self.state();
        let socket = state
            .pointer(&format!("/teams/{}/tmux_socket", self.name))
            .or_else(|| state.get("tmux_socket"))?
            .as_str()?;
        Some(PathBuf::from(socket))
    }

    /// `pane_id pane_pid` rows of the team's tmux server (sorted; empty when gone).
    fn panes(&self) -> Vec<String> {
        let Some(socket) = self.team_socket() else { return Vec::new() };
        match Command::new(&self.tmux).arg("-S").arg(&socket).args(["list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"]).output() {
            Ok(output) if output.status.success() => {
                let mut rows: Vec<String> = String::from_utf8_lossy(&output.stdout).lines().map(str::to_string).collect();
                rows.sort();
                rows
            }
            _ => Vec::new(),
        }
    }

    fn pane_ids(&self) -> Vec<String> {
        self.panes().iter().filter_map(|row| row.split_whitespace().next().map(str::to_string)).collect()
    }

    /// Host registry receipts for this team under the hermetic HOME.
    fn registry_receipts(&self) -> Vec<PathBuf> {
        let dir = self.home.join(".team-agent/leaders");
        std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().and_then(|e| e.to_str()) == Some("json")
                    && std::fs::read_to_string(path)
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .is_some_and(|v| v["team_key"].as_str() == Some(self.name.as_str()))
            })
            .collect()
    }

    fn team_status(&self) -> Value {
        self.state().pointer(&format!("/teams/{}/status", self.name)).cloned().unwrap_or(Value::Null)
    }

    fn listed_live_in_leaders(&self) -> bool {
        let (_, value) = self.json(&["leaders", "--json"]);
        value["leaders"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["team_key"].as_str() == Some(self.name.as_str()) && row["status"] == "LIVE")
    }

    fn stop_agent(&self, agent: &str) -> Value {
        let (code, value) = self.json(&["stop", agent, "--team", &self.name, "--json"]);
        assert!(code == Some(0) && value["ok"] == true, "fixture: stop {agent} must succeed: {value}");
        let row = self.row(agent);
        assert!(row["status"] == "stopped", "fixture: stopped row expected: {row}");
        row
    }
}

impl Drop for Team {
    fn drop(&mut self) {
        let socket = self.team_socket();
        let _ = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args(["stop", "--json", "--workspace"])
            .arg(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", &self.path_env)
            .env("TMUX_TMPDIR", &self.tmux_tmpdir)
            .env("TMUX", format!("{},0,0", self.caller_socket.display()))
            .env("TMUX_PANE", &self.caller_pane)
            .stdin(Stdio::null())
            .output();
        if let Some(socket) = socket {
            if socket != self.caller_socket && socket.exists() {
                let _ = Command::new(&self.tmux).arg("-S").arg(&socket).arg("kill-server").output();
            }
        }
        let _ = Command::new(&self.tmux).arg("-S").arg(&self.caller_socket).arg("kill-server").output();
        if let Some(mut reaper) = self.reaper.take() {
            drop(reaper.stdin.take());
            let _ = reaper.wait();
        }
    }
}

fn plans_start_for(value: &Value, agent: &str) -> bool {
    value["ok"] == true
        && value["steps"].as_array().into_iter().flatten().any(|step| {
            step["agent"] == agent && step["action"].as_str().is_some_and(|a| a.starts_with("start"))
        })
}

/// Every JSON object in `value`, depth-first.
fn objects(value: &Value) -> Vec<&serde_json::Map<String, Value>> {
    let mut out = Vec::new();
    let mut stack = vec![value];
    while let Some(v) = stack.pop() {
        match v {
            Value::Object(map) => {
                out.push(map);
                stack.extend(map.values());
            }
            Value::Array(items) => stack.extend(items.iter()),
            _ => {}
        }
    }
    out
}

/// S4 rules for a stop whose requested scope physically completed.
fn envelope_violations(label: &str, code: Option<i32>, value: &Value) -> Vec<String> {
    let mut bad = Vec::new();
    if code != Some(0) {
        bad.push(format!("{label}: exit code {code:?}, expected 0"));
    }
    if value["ok"] != true {
        bad.push(format!("{label}: ok={}, expected true", value["ok"]));
    }
    if matches!(value["status"].as_str(), Some("partial" | "failed")) {
        bad.push(format!("{label}: status={}, expected a completed status", value["status"]));
    }
    if value.get("configuration_note").is_some() {
        bad.push(format!("{label}: a stop envelope carries no configuration-edit `configuration_note`"));
    }
    if value["current_state"] == "unknown" {
        bad.push(format!("{label}: current_state=\"unknown\" after confirmed effects"));
    }
    for obj in objects(value) {
        let killed = obj.get("killed_sessions").and_then(Value::as_array).is_some_and(|s| !s.is_empty());
        if killed && obj.get("session_killed") == Some(&Value::Bool(false)) {
            bad.push(format!("{label}: killed_sessions={} contradicts session_killed=false", obj["killed_sessions"]));
        }
        if let Some(residuals) = obj.get("residuals").and_then(Value::as_object) {
            if residuals.values().any(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
                bad.push(format!("{label}: residuals must be empty for a completed stop: {}", Value::Object(residuals.clone())));
            }
        }
        if obj.contains_key("receipt") || obj.contains_key("residuals") {
            if let Some(error) = obj.get("error").filter(|e| !e.is_null()) {
                bad.push(format!("{label}: a completed stop carries no error: {error}"));
            }
        }
        if let Some(Value::Object(receipt)) = obj.get("receipt") {
            if let Some(error) = receipt.get("error").filter(|e| !e.is_null()) {
                bad.push(format!("{label}: step receipt error on a completed stop: {error}"));
            }
        }
    }
    bad.sort();
    bad.dedup();
    bad
}

/// S1 outcome checks shared by S1a/S1b/S2 after a stop of a seat then of the team.
fn assert_target_seat_then_team_stop_complete(team: &Team, seat: &str, others: &[&str], label: &str) {
    let mut bad = Vec::new();
    let seat_pane = team.row(seat)["pane_id"].as_str().map(str::to_string);
    let (code, seat_stop) = team.json(&["stop", seat, "--team", &team.name, "--json"]);
    if code != Some(0) || seat_stop["ok"] != true {
        bad.push(format!("{label}.seat-stop: `stop {seat} --team {}` must exit 0 with ok:true; got exit {code:?}: {seat_stop}", team.name));
    }
    if team.row(seat)["status"] != "stopped" {
        bad.push(format!("{label}.seat-stop: the seat row must be stopped: {}", team.row(seat)));
    }
    if let Some(pane) = &seat_pane {
        if team.pane_ids().contains(pane) {
            bad.push(format!("{label}.seat-stop: the seat's pane {pane} must be gone: {:?}", team.panes()));
        }
    }
    let (code, team_stop) = team.json(&["stop", "--team", &team.name, "--json"]);
    if code != Some(0) || team_stop["ok"] != true {
        bad.push(format!("{label}.team-stop: `stop --team {}` must exit 0 with ok:true; got exit {code:?}: {team_stop}", team.name));
    }
    if !team.panes().is_empty() {
        bad.push(format!("{label}.team-stop: the team's panes must be gone: {:?}", team.panes()));
    }
    for agent in std::iter::once(&seat).chain(others.iter()) {
        if team.row(agent)["status"] != "stopped" {
            bad.push(format!("{label}.team-stop: row {agent} must be stopped: {}", team.row(agent)));
        }
    }
    let status = team.team_status();
    if !status.as_str().is_some_and(|s| TERMINAL_TEAM_STATUSES.contains(&s)) {
        bad.push(format!("{label}.team-stop: teams.{}.status must be terminal after a completed stop; got {status}", team.name));
    }
    let receipts = team.registry_receipts();
    if !receipts.is_empty() {
        bad.push(format!("{label}.team-stop: the team's host registry receipt must be removed: {receipts:?}"));
    }
    if team.listed_live_in_leaders() {
        bad.push(format!("{label}.team-stop: `leaders` must not list the stopped team LIVE"));
    }
    assert!(bad.is_empty(), "{label} violations:\n  - {}", bad.join("\n  - "));
}

// ─────────────────────────────── RED ───────────────────────────────

/// S1a — incident replica: a retired sibling team's stale row names a live root daemon
/// whose recorded spawn predates the host boot. The target's seat stop and team stop both
/// complete and report success, and the team ends terminal and unregistered.
#[test]
fn s1a_foreign_shutdown_team_with_preboot_root_pid_never_fails_the_target_seat_or_team_stop() {
    let daemon = root_daemon_pid();
    let team = Team::new("s1a", &["s1", "s2"]);
    team.seed_foreign_shutdown_team(daemon, boot_secs() as f64 - 30.0 * 86_400.0);
    assert_target_seat_then_team_stop_complete(&team, "s1", &["s2"], "S1a");
    assert!(lstart(daemon).is_some(), "S1a: the root daemon {daemon} is only read, never touched");
}

/// S1b — scope: the same retired sibling row, but spawned after boot, so its carrier is
/// genuinely unverifiable even with a correct reuse proof. Foreign history must neither
/// refuse nor degrade the target's stop.
#[test]
fn s1b_foreign_shutdown_team_with_unverifiable_root_pid_never_fails_the_target_seat_or_team_stop() {
    require_uptime(POST_BOOT_AGE_SECS + 300);
    let daemon = root_daemon_pid();
    let team = Team::new("s1b", &["s1", "s2"]);
    team.seed_foreign_shutdown_team(daemon, now_secs() - POST_BOOT_AGE_SECS as f64);
    assert_target_seat_then_team_stop_complete(&team, "s1", &["s2"], "S1b");
}

/// S2 — reuse proof without a readable birth: the target's own explicitly stopped seat
/// names a live root daemon whose birth this user cannot read, and the recorded spawn
/// predates the host boot. That pid cannot be the carrier: stop is an already_stopped
/// no-op, start plans and executes with a new carrier, and the team stop completes.
#[cfg(target_os = "macos")]
#[test]
fn s2_preboot_spawn_proves_reuse_even_when_the_live_birth_is_unreadable() {
    let daemon = root_daemon_pid();
    assert!(birth_token(daemon).is_none(), "precondition: root daemon {daemon} birth must be unreadable");
    let team = Team::new("s2", &["s1", "s2"]);
    team.stop_agent("s2");
    let preboot = rfc3339(boot_secs() as f64 - 30.0 * 86_400.0);
    team.patch_row("s2", |row| {
        row.insert("pane_pid".into(), Value::from(daemon));
        row.insert("spawned_at".into(), Value::from(preboot.clone()));
        row.remove("pane_birth_identity");
    });
    let mut bad = Vec::new();
    let (code, stop) = team.json(&["stop", "s2", "--team", &team.name, "--json"]);
    if !(code == Some(0) && stop["ok"] == true && stop["status"] == "already_stopped") || identity_refusal(&stop) {
        bad.push(format!("S2.stop: stop of a stopped seat whose pid was reused across a boot is an already_stopped no-op (exit 0); got exit {code:?}: {stop}"));
    }
    let (_, dry) = team.json(&["start", "s2", "--team", &team.name, "--dry-run", "--json"]);
    if !plans_start_for(&dry, "s2") || identity_refusal(&dry) {
        bad.push(format!("S2.start-dry-run: start must plan without an identity refusal: {dry}"));
    }
    let (code, started) = team.json(&["start", "s2", "--team", &team.name, "--json"]);
    if code != Some(0) || started["ok"] != true || identity_refusal(&started) {
        bad.push(format!("S2.start: start must execute (exit 0, ok:true): exit {code:?}: {started}"));
    } else {
        team.wait_running(&["s2"]);
        let row = team.row("s2");
        if row["pane_pid"].as_u64() == Some(u64::from(daemon)) {
            bad.push(format!("S2.start: the started seat records its own carrier, never the reused pid: {row}"));
        }
    }
    let (code, team_stop) = team.json(&["stop", "--team", &team.name, "--json"]);
    if code != Some(0) || team_stop["ok"] != true {
        bad.push(format!("S2.team-stop: must exit 0 with ok:true: exit {code:?}: {team_stop}"));
    }
    assert!(bad.is_empty(), "S2 violations:\n  - {}", bad.join("\n  - "));
}

// ─────────────────────────────── GUARD ───────────────────────────────

/// S3 GUARD — fail-closed in scope: the target's own RUNNING seat records a carrier pid
/// that names a live, test-owned process whose recorded birth is unreadable (null).
/// The pid is never signalled. Neither the seat stop nor the team stop reports a clean
/// success, and the team stop names the pid.
#[test]
fn s3_guard_in_scope_unverifiable_carrier_is_never_signalled_or_reported_clean() {
    let team = Team::new("s3", &["s1", "s2"]);
    let sentinel = Sentinel::spawn(&team.root);
    let spawned = rfc3339(sentinel.born_after - 1.0);
    let pid = sentinel.root_pid;
    team.patch_row("s2", |row| {
        row.insert("pane_pid".into(), Value::from(pid));
        row.insert("spawned_at".into(), Value::from(spawned.clone()));
        row.insert("pane_birth_identity".into(), Value::Null);
    });
    let mut bad = Vec::new();
    let (code, seat_stop) = team.json(&["stop", "s2", "--team", &team.name, "--json"]);
    std::thread::sleep(Duration::from_millis(300));
    if !sentinel.intact() {
        bad.push(format!("S3.seat-stop: the unverifiable in-scope pid {pid} was signalled: {seat_stop}"));
    }
    if code == Some(0) && seat_stop["ok"] == true {
        bad.push(format!("S3.seat-stop: an unverifiable in-scope carrier must not yield a clean success: {seat_stop}"));
    }
    let (code, team_stop) = team.json(&["stop", "--team", &team.name, "--json"]);
    std::thread::sleep(Duration::from_millis(300));
    if !sentinel.intact() {
        bad.push(format!("S3.team-stop: the unverifiable in-scope pid {pid} was signalled: {team_stop}"));
    }
    if code == Some(0) && team_stop["ok"] == true {
        bad.push(format!("S3.team-stop: an unverifiable in-scope carrier must not yield a clean success: {team_stop}"));
    }
    if !team_stop.to_string().contains(&pid.to_string()) {
        bad.push(format!("S3.team-stop: the receipt must name the unverifiable in-scope pid {pid}: {team_stop}"));
    }
    assert!(bad.is_empty(), "S3 violations:\n  - {}", bad.join("\n  - "));
}

// ─────────────────────────────── S4 ───────────────────────────────

/// S4a — truthful envelope on the clean path (no foreign history).
#[test]
fn s4a_clean_seat_and_team_stop_envelopes_are_truthful() {
    let team = Team::new("s4a", &["s1", "s2"]);
    let (code, seat_stop) = team.json(&["stop", "s1", "--team", &team.name, "--json"]);
    let mut bad = envelope_violations("S4a.seat-stop", code, &seat_stop);
    let (code, team_stop) = team.json(&["stop", "--team", &team.name, "--json"]);
    bad.extend(envelope_violations("S4a.team-stop", code, &team_stop));
    assert!(bad.is_empty(), "S4a violations:\n  - {}\n--- seat stop ---\n{seat_stop:#}\n--- team stop ---\n{team_stop:#}", bad.join("\n  - "));
}

/// S4b — the same envelope rules when a retired sibling's unverifiable row is present (the
/// field shape): confirmed effects and empty residuals are a success.
#[test]
fn s4b_team_stop_envelope_with_foreign_history_is_truthful() {
    require_uptime(POST_BOOT_AGE_SECS + 300);
    let daemon = root_daemon_pid();
    let team = Team::new("s4b", &["s1"]);
    team.seed_foreign_shutdown_team(daemon, now_secs() - POST_BOOT_AGE_SECS as f64);
    let (code, team_stop) = team.json(&["stop", "--team", &team.name, "--json"]);
    let bad = envelope_violations("S4b.team-stop", code, &team_stop);
    assert!(bad.is_empty(), "S4b violations:\n  - {}\n--- team stop ---\n{team_stop:#}", bad.join("\n  - "));
}
