// real-machine isolation: each private tmux server starts with env_clear,
// private HOME and a fixture PATH; TEAM_AGENT_WORKSPACE cannot escape this root.
//! Multi-leader auto-isolation RED suite (GraphEngineering incident, 2026-11-25).
//!
//! Incident: two Pi leaders in ONE workspace on one tmux socket. The second leader got
//! `claim_refused(previous_owner_alive_refused)`, shared the first leader's
//! `leader_session_uuid`, and created a second team with an explicit `--team`. From then on:
//! - `start <seat> --team current` returned "running" while `state.json teams.current`
//!   silently kept the stopped/explicit_stop row (lifecycle authority of the literal team
//!   `current` was mapped to the top-level peer team);
//! - every send to that live worker returned `ok:true status:"stored" live:false
//!   recipient_not_running`;
//! - the next `start` orphan-killed the live, seat-bound pane;
//! - bypass audit events named the peer team's start-source;
//! - `team-agent leaders` listed a dead provider shell as LIVE and had no pane locator.
//!
//! Locked user decisions under test (see `CONTRACT.md`):
//! - D1: the first CLI-launched leader keeps `current`. Every later CLI-launched leader that
//!   finds `current` owned by a live leader allocates an unoccupied `leader-<uuid_prefix>`
//!   team, plus a fresh random `leader_session_uuid`, BEFORE the provider spawns.
//! - D2: bare `start` from a worker pane is refused. A plain external shell selects the
//!   only alive team, and refuses with the `--team` choices when two or more are alive.
//! - D3: an explicit `--team` owned by a live peer leader is refused for start and stop.
//! - D4: inside a leader, unscoped commands stay on its own team. A qualified
//!   `<workspace>::<team>/leader` address always resolves.
//! - D5: a bare relaunch after a leader exit is a new leader and a new team. It never
//!   hijacks the old one.
//! - D6: a split-brain projection is repaired by `start` without replaying stored history.
//! - D7 (live run #3 finding): a leader's bare lifecycle commands never claim, register or
//!   unregister a peer team, and never touch its owner, receiver or workers, even after the
//!   peer leader's provider has exited.
//!   This also holds after the leader has stopped its own team (its registry entry is gone):
//!   it never falls back to the top-level peer team for claim, status or start (r23).
//! - M1.4 (live run #4 finding): concurrent bare starts from two leaders each stay in their own
//!   team: own tmux session, own start-source, own `session_name`, and a state row equal to the live pane (r24).
//! - D4 defense in depth (live run #4 MS11 finding): a team stop never signals a process, pane
//!   or session of a peer team, even when its own `session_name` is corrupted to the peer's session (r25).
//! - K1: a stored-only send keeps its exit-0 JSON contract and says so in plain text.
//! - K2: every leader provider gets a per-launch team MCP binding; inherited identity is
//!   scrubbed.
//! - K4: `leaders --json` carries verified physical locators and never the binding nonce.
//!
//! Hermetic fixture:
//! - An isolated root holds HOME, TMUX_TMPDIR, provider stubs and the
//!   workspace.
//! - An outer tmux server plays the user's terminals. Each leader is launched with the
//!   public `team-agent <provider>` from its own outer window, so the launcher has a real
//!   tty.
//! - The provider stubs record argv and accept local commands as real pane descendants.
//!   Only Codex applies a native shell-environment policy before invoking its tools.
//! - Workers are the built-in fake provider.
//! - No real model, credential or host tmux server is touched.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::{Duration, Instant};

type Env = BTreeMap<String, String>;

static SEQ: AtomicUsize = AtomicUsize::new(0);
const FAKE: &[&str] = &["--provider", "fake", "--model", "fake", "--bypass", "false"];
const NOT_LIVE_PHRASE: &str = "stored in inbox only — NOT delivered live";
const LEADER_UP: Duration = Duration::from_secs(45);
/// The launcher spawns the provider before its claim and team row land in state
/// (observed up to ~1.4 s later); `launch_in` settles on that record for this long.
const CLAIM_SETTLE: Duration = Duration::from_secs(10);
const CLI_LIMIT: Duration = Duration::from_secs(150);
const SETTLE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(150);
const POISON_SESSION_FILE: &str = "/poison/leader-session.jsonl";
const POISON_SESSION_ID: &str = "poison-leader-session-id";
const POISON_MODEL: &str = "poison/leader-model";

// ───────────────────────────── fixture ─────────────────────────────

fn ta_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_team-agent"))
}

fn which(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].iter().map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{name} must be installed for this hermetic suite"))
}


fn wait_until(what: &str, limit: Duration, mut probe: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if probe() {
            return true;
        }
        if Instant::now() >= deadline {
            eprintln!("wait_until timed out: {what}");
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[derive(Debug)]
struct Out {
    argv: Vec<String>,
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn json(&self) -> Value {
        let text = self.stdout.trim();
        serde_json::from_str(text)
            .or_else(|_| {
                let start = text.find('{').unwrap_or(0);
                serde_json::from_str(&text[start..])
            })
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {self:?}"))
    }
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
    fn refused(&self) -> bool {
        self.code != 0 || serde_json::from_str::<Value>(self.stdout.trim()).is_ok_and(|v| v["ok"] == json!(false))
    }
}

#[derive(Clone, Debug)]
struct Leader {
    provider: String,
    dir: PathBuf,
    team: String,
    uuid: String,
    pid: u32,
    pane: String,
    socket: String,
    env: Env,
    argv: Vec<String>,
}

impl Leader {
    fn submit(&self, request: Value) {
        let next = self.dir.join("next");
        fs::write(&next, request.to_string()).unwrap();
        fs::rename(next, self.dir.join("request")).unwrap();
    }
    fn team(&self) -> String {
        self.team.clone()
    }
    fn uuid(&self) -> String {
        self.uuid.clone()
    }
    fn arg_after(&self, flag: &str) -> Option<String> {
        self.argv.iter().position(|a| a == flag).and_then(|i| self.argv.get(i + 1)).cloned()
    }
}

#[derive(Clone, Debug)]
struct Pane {
    id: String,
    session: String,
    window: String,
    pid: u32,
}

struct Rig {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    tmux_tmpdir: PathBuf,
    stub: PathBuf,
    log: PathBuf,
    outer: PathBuf,
    tmux: PathBuf,
    windows: AtomicUsize,
    clients: std::sync::Mutex<Vec<std::process::Child>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if std::env::var("TEAM_AGENT_KEEP_TEST_PROCESSES").as_deref() == Ok("1") {
            eprintln!("keeping multi-leader rig {}", self.root.display());
            return;
        }
        for socket in sockets_under(&self.tmux_tmpdir) {
            let _ = Command::new(&self.tmux).arg("-S").arg(&socket).arg("kill-server").output();
        }
        let _ = Command::new(&self.tmux).arg("-S").arg(&self.outer).arg("kill-server").output();
        for child in self.clients.get_mut().unwrap() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if std::env::var("TEAM_AGENT_KEEP_TEST_TMP").as_deref() != Ok("1") {
            // Processes that lost their tmux server may still flush a last write into the
            // root; retry until the tree is really gone (bounded).
            for _ in 0..50 {
                let _ = fs::remove_dir_all(&self.root);
                if !self.root.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn sockets_under(dir: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_socket() {
                out.push(entry.path());
            }
        }
    }
    out
}

const STUB: &str = r#"#!/bin/sh
case "$1" in
  --version) echo "@VERSION@"; exit 0;;
  --list-models) printf 'provider  model  context\nfake  fake-model  1000\n'; exit 0;;
esac
[ -n "$TMUX_PANE" ] || exit 0
d="@LOG@/@NAME@-$$"
mkdir -p "$d"
for a in "$@"; do printf '%s\0' "$a"; done > "$d/argv"
pwd -P > "$d/cwd"
env > "$d/env.tmp" && mv "$d/env.tmp" "$d/env"
exec @HOST@ "@PYTHON@" -I -c '
import json, os, socket, subprocess, sys, time
from pathlib import Path
d = Path(sys.argv[1])
request = d / "request"
args = (d / "argv").read_text().split("\0")
# Under a Pi host the scripted child ends with it.
hosted = len(sys.argv) > 2 and os.getppid()
while not hosted or os.getppid() == hosted:
    if not request.exists():
        time.sleep(0.05)
        continue
    spec = json.loads(request.read_text())
    request.unlink()
    env = spec.get("policy") or dict(os.environ)
    if hosted and "--session-id" in args:
        # Pi names its own session to every tool it runs.
        env["PI_SESSION_ID"] = args[args.index("--session-id") + 1]
    env.update(spec.get("extra", {}))
    if "rpc" in spec:
        with socket.socket(socket.AF_UNIX) as stream:
            stream.connect(spec["rpc"])
            subprocess.run(spec["argv"], stdin=stream, stdout=stream, env=env)
    else:
        with (d / "out").open("wb") as stdout, (d / "err").open("wb") as stderr:
            result = subprocess.run(spec["argv"], stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr, env=env)
        (d / "tmp").write_text(str(result.returncode))
        (d / "tmp").rename(d / "done")
' "$d" @HOSTED@
"#;

impl Rig {
    fn new(tag: &str) -> Self {
        let base = std::env::var_os("TEAM_AGENT_TEST_TMP").map(PathBuf::from).unwrap_or_else(|| {
            if Path::new("/private/tmp").is_dir() { PathBuf::from("/private/tmp") } else { std::env::temp_dir() }
        });
        let root = base.join(format!("mlai-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        for sub in ["ws", "home/.team-agent/leaders", "tmux", "stub", "log"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let root = fs::canonicalize(root).unwrap();
        let rig = Self {
            ws: root.join("ws"),
            home: root.join("home"),
            tmux_tmpdir: root.join("tmux"),
            stub: root.join("stub"),
            log: root.join("log"),
            outer: root.join("outer.sock"),
            tmux: which("tmux"),
            windows: AtomicUsize::new(0),
            clients: Default::default(),
            root,
        };
        for (name, version) in [("pi", "1.6.0"), ("claude", "2.1.0 (Claude Code)"), ("codex", "codex-cli 0.80.0")] {
            // Only a Pi seat is recognised by its process identity (see `support/pi_host.js`).
            let host = if name == "pi" {
                format!("'{}' '{}/tests/support/pi_host.js'", which("node").display(), env!("CARGO_MANIFEST_DIR"))
            } else {
                String::new()
            };
            let script = STUB
                .replace("@HOSTED@", if name == "pi" { "hosted" } else { "" })
                .replace("@HOST@", &host)
                .replace("@VERSION@", version)
                .replace("@PYTHON@", which("python3").to_str().unwrap())
                .replace("@LOG@", rig.log.to_str().unwrap())
                .replace("@NAME@", name);
            let path = rig.stub.join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(ta_binary(), rig.stub.join("team-agent")).unwrap();
        rig
    }

    fn base_env(&self) -> Env {
        let tmux_dir = self.tmux.parent().unwrap().display().to_string();
        let mut env = Env::new();
        env.insert("HOME".into(), self.home.display().to_string());
        env.insert("TMUX_TMPDIR".into(), self.tmux_tmpdir.display().to_string());
        env.insert("PATH".into(), format!("{}:{tmux_dir}:/usr/bin:/bin:/usr/sbin:/sbin", self.stub.display()));
        env.insert("LANG".into(), "en_US.UTF-8".into());
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("USER".into(), std::env::var("USER").unwrap_or_else(|_| "tester".into()));
        env
    }

    fn workspace(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::canonicalize(path).unwrap()
    }

    fn provider_dirs(&self, provider: &str) -> BTreeSet<PathBuf> {
        fs::read_dir(&self.log)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&format!("{provider}-"))))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Open one user terminal (an outer tmux window) and run the public
    /// `team-agent <provider>` launcher in it, exactly as a user would.
    fn launch(&self, provider: &str, extra_env: &[(&str, &str)]) -> Leader {
        self.launch_in(&self.ws, provider, extra_env)
    }

    fn launch_in(&self, workspace: &Path, provider: &str, extra_env: &[(&str, &str)]) -> Leader {
        self.launch_cli(workspace, provider, extra_env, false)
    }

    fn launch_cli(&self, workspace: &Path, provider: &str, extra_env: &[(&str, &str)], external: bool) -> Leader {
        let before = self.provider_dirs(provider);
        let mut env = self.base_env();
        for (k, v) in extra_env {
            env.insert((*k).into(), (*v).into());
        }
        let n = self.windows.fetch_add(1, Ordering::SeqCst);
        let window = format!("L{n}");
        if external {
            let out = Command::new(&self.tmux)
                .env_clear()
                .envs(&env)
                .arg("-S")
                .arg(&self.outer)
                .args([
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    "user",
                    "-n",
                    &window,
                    "-x",
                    "200",
                    "-y",
                    "50",
                    "-c",
                ])
                .arg(workspace)
                .args(["team-agent", provider, "--external-leader"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "outer terminal {window} failed: {out:?}"
            );
        } else {
            // A fresh pty outside tmux; the launcher creates its own managed session.
            let child = Command::new(which("python3"))
                .args([
                    "-I",
                    "-c",
                    // Python 3.9 keeps waiting on stdin after a macOS PTY EOF.
                    // Report EOF as EIO, as on Linux, so spawn reaps the launcher.
                    r#"import errno, os, pty, sys
def read_master(fd):
    data = os.read(fd, 1024)
    if not data:
        raise OSError(errno.EIO, "pty closed")
    return data
sys.exit(os.waitstatus_to_exitcode(pty.spawn(sys.argv[1:], master_read=read_master)))"#,
                    "team-agent",
                    provider,
                ])
                .current_dir(workspace)
                .env_clear()
                .envs(&env)
                .stdin(Stdio::piped())
                .stdout(fs::File::create(self.log.join(&window)).unwrap())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            self.clients.lock().unwrap().push(child);
        }
        let workspace_text = workspace.display().to_string();
        let mut found: Option<PathBuf> = None;
        let up = wait_until(&format!("{provider} leader {window} up"), LEADER_UP, || {
            found = self
                .provider_dirs(provider)
                .difference(&before)
                .find(|dir| {
                    dir.join("env").is_file()
                        && fs::read_to_string(dir.join("cwd"))
                            .is_ok_and(|path| path.trim() == workspace_text)
                })
                .cloned();
            found.is_some()
        });
        if !up {
            let log = fs::read_to_string(self.log.join(&window)).unwrap_or_default();
            panic!("{provider} leader in {window} never reached its provider: {log}");
        }
        let dir = found.unwrap();
        let pid = dir.file_name().unwrap().to_str().unwrap().rsplit('-').next().unwrap().parse().unwrap();
        let env = parse_env(&fs::read_to_string(dir.join("env")).unwrap());
        let argv = fs::read(dir.join("argv")).unwrap()
            .split(|b| *b == 0).filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned()).collect();
        let pane = env.get("TMUX_PANE").cloned().unwrap_or_default();
        let socket = env.get("TMUX").and_then(|t| t.split(',').next()).unwrap_or_default().to_string();
        assert!(!pane.is_empty() && !socket.is_empty(), "leader provider must run inside a tmux pane: {env:?}");
        let state_path = workspace.join(".team/runtime/state.json");
        let mut binding = None;
        wait_until(
            &format!("{provider} leader {window} claim settled"),
            CLAIM_SETTLE,
            || {
                let state: Value = fs::read(&state_path)
                    .ok()
                    .and_then(|s| serde_json::from_slice(&s).ok())
                    .unwrap_or_default();
                binding =
                    state["teams"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .find_map(|(team, node)| {
                            let owner = &node["team_owner"];
                            if owner["pane_id"] != pane
                                || node["leader_receiver"]["tmux_socket"] != socket
                            {
                                return None;
                            }
                            Some((
                                team.clone(),
                                owner["leader_session_uuid"].as_str()?.to_owned(),
                            ))
                        });
                binding.is_some()
            },
        );
        let (team, uuid) =
            binding.unwrap_or_else(|| panic!("no live owner for {provider} {socket}:{pane}"));
        Leader {
            provider: provider.into(),
            pid,
            pane,
            socket,
            env,
            argv,
            dir,
            team,
            uuid,
        }
    }

    fn dual_pi(&self) -> (Leader, Leader) {
        let l1 = self.launch("pi", &[]);
        let l2 = self.launch("pi", &[]);
        (l1, l2)
    }

    fn ta_in(&self, cwd: &Path, env: &Env, args: &[&str]) -> Out {
        let mut child = Command::new(ta_binary())
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = drain(child.stdout.take().unwrap());
        let stderr = drain(child.stderr.take().unwrap());
        let deadline = Instant::now() + CLI_LIMIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("team-agent {args:?} exceeded {CLI_LIMIT:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Out {
            argv: std::iter::once("team-agent".to_string()).chain(args.iter().map(|s| (*s).to_string())).collect(),
            code: status.code().unwrap_or(-1),
            stdout: stdout.join().unwrap(),
            stderr: stderr.join().unwrap(),
        }
    }

    /// Run a CLI command from inside `leader`'s tool shell (its provider's env, cwd = workspace).
    fn as_leader(&self, leader: &Leader, args: &[&str]) -> Out {
        self.as_leader_with(leader, &[], args)
    }

    fn as_leader_with(&self, leader: &Leader, extra: &[(&str, &str)], args: &[&str]) -> Out {
        let done = leader.dir.join("done");
        let _ = fs::remove_file(&done);
        let argv: Vec<String> = std::iter::once("team-agent")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        let extra: BTreeMap<_, _> = extra.iter().copied().collect();
        let mut request = json!({"argv":argv,"extra":extra});
        if leader.provider == "codex" {
            request["policy"] = json!(codex_tool_env(leader));
        }
        leader.submit(request);
        assert!(
            wait_until("native shell reply", CLI_LIMIT, || done.is_file()),
            "timeout: {args:?}"
        );
        Out {
            argv,
            code: fs::read_to_string(done).unwrap().parse().unwrap(),
            stdout: fs::read_to_string(leader.dir.join("out")).unwrap(),
            stderr: fs::read_to_string(leader.dir.join("err")).unwrap(),
        }
    }

    /// Run a CLI command from a plain external shell (no tmux, no Team Agent identity).
    fn plain(&self, args: &[&str]) -> Out {
        self.ta_in(&self.ws, &self.base_env(), args)
    }

    fn start_fake(&self, leader: &Leader, agent: &str, team: Option<&str>) -> Out {
        let mut args = vec!["start", agent];
        args.extend_from_slice(FAKE);
        if let Some(team) = team {
            args.extend_from_slice(&["--team", team]);
        }
        args.push("--json");
        self.as_leader(leader, &args)
    }

    fn state(&self) -> Value {
        read_json(&self.ws.join(".team/runtime/state.json"))
    }

    fn events(&self) -> Vec<Value> {
        fs::read_to_string(self.ws.join(".team/logs/events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn row(&self, team: &str, agent: &str) -> Value {
        self.state().pointer(&format!("/teams/{team}/agents/{agent}")).cloned().unwrap_or(Value::Null)
    }

    fn panes(&self, socket: &str) -> Vec<Pane> {
        let out = Command::new(&self.tmux)
            .args(["-S", socket, "list-panes", "-a", "-F", "#{pane_id}\t#{session_name}\t#{window_name}\t#{pane_pid}\t#{pane_dead}"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                (f.len() == 5 && f[4] == "0").then(|| Pane {
                    id: f[0].into(),
                    session: f[1].into(),
                    window: f[2].into(),
                    pid: f[3].parse().unwrap_or(0),
                })
            })
            .collect()
    }

    fn pane_alive(&self, socket: &str, pane: &str) -> bool {
        self.panes(socket).iter().any(|p| p.id == pane)
    }

    /// The live tmux pane of `agent` in `team`'s worker session (window named after the agent).
    fn agent_pane(&self, socket: &str, team: &str, agent: &str) -> Option<Pane> {
        let suffix = format!("-{team}");
        self.panes(socket).into_iter().find(|p| p.window == agent && p.session.ends_with(&suffix))
    }

    fn pane_text(&self, socket: &str, pane: &str) -> String {
        let out = Command::new(&self.tmux)
            .args(["-S", socket, "capture-pane", "-p", "-J", "-S", "-400", "-t", pane])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn wait_worker_ready(&self, socket: &str, team: &str, agent: &str) -> Pane {
        let mut pane = None;
        let marker = format!("TEAM_AGENT_FAKE_READY agent={agent}");
        let ok = wait_until(&format!("{team}/{agent} fake pane ready"), SETTLE, || {
            pane = self.agent_pane(socket, team, agent).filter(|p| self.pane_text(socket, &p.id).contains(&marker));
            pane.is_some()
        });
        assert!(ok, "{team}/{agent}: no live, ready worker pane in a `-{team}` session; panes={:?} state_row={}",
            self.panes(socket), self.row(team, agent));
        pane.unwrap()
    }

    fn seat_endpoint(&self, team: &str, agent: &str) -> Option<String> {
        let path = self.ws.join(format!(".team/station-v1/{team}/seats/{agent}.json"));
        path.exists().then(|| read_json(&path).pointer("/endpoint/pane_id").and_then(Value::as_str).map(str::to_string)).flatten()
    }

    fn leaders(&self) -> (Out, Vec<Value>) {
        // The rig sits under the system temp dir, which the default `leaders` view hides;
        // list from a private TMPDIR so the rig's workspaces count as ordinary ones.
        let listing = self.root.join("listing-tmp");
        fs::create_dir_all(&listing).unwrap();
        let mut env = self.base_env();
        env.insert("TMPDIR".into(), listing.display().to_string());
        let out = self.ta_in(&self.ws, &env, &["leaders", "--json"]);
        let ws = self.ws.display().to_string();
        let entries = out.json()["leaders"].as_array().cloned().unwrap_or_default()
            .into_iter().filter(|e| e["workspace"].as_str() == Some(ws.as_str())).collect();
        (out, entries)
    }

    fn kill_provider(&self, leader: &Leader) {
        let _ = Command::new("kill").args(["-9", &leader.pid.to_string()]).output();
        let gone = wait_until("provider process gone", SETTLE, || {
            Command::new("kill").args(["-0", &leader.pid.to_string()]).output().is_ok_and(|o| !o.status.success())
        });
        assert!(gone, "fixture: provider pid {} did not exit", leader.pid);
    }
}

fn drain(mut stream: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stream.read_to_string(&mut text);
        text
    })
}

fn parse_env(text: &str) -> Env {
    let mut env = Env::new();
    let mut last: Option<String> = None;
    for line in text.lines() {
        match line.split_once('=') {
            Some((k, v)) if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
                env.insert(k.into(), v.into());
                last = Some(k.into());
            }
            _ => {
                if let Some(k) = &last {
                    let value = env.get_mut(k).unwrap();
                    value.push('\n');
                    value.push_str(line);
                }
            }
        }
    }
    env
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn inbox_text(ws: &Path, team: &str, agent: &str) -> String {
    let dir = ws.join(format!(".team/inbox/{team}/{agent}"));
    fs::read_dir(dir)
        .map(|entries| {
            entries.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                .map(|e| fs::read_to_string(e.path()).unwrap_or_default()).collect::<Vec<_>>().join("\n")
        })
        .unwrap_or_default()
}

fn all_inbox_text(ws: &Path) -> String {
    let mut text = String::new();
    let mut stack = vec![ws.join(".team/inbox")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "jsonl") {
                text.push_str(&fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    text
}

fn agents_everywhere(state: &Value) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    if let Some(agents) = state["agents"].as_object() {
        ids.extend(agents.keys().cloned());
    }
    for team in state["teams"].as_object().into_iter().flat_map(|t| t.values()) {
        if let Some(agents) = team["agents"].as_object() {
            ids.extend(agents.keys().cloned());
        }
    }
    ids
}

fn status_names(out: &Out) -> BTreeSet<String> {
    out.json()["nodes"].as_array().unwrap_or_else(|| panic!("status must return nodes: {out:?}"))
        .iter().filter_map(|n| n["name"].as_str().map(str::to_string)).collect()
}

#[track_caller]
fn ok(out: &Out, what: &str) -> Value {
    assert!(out.code == 0, "{what}: argv={:?} exit={} stdout={} stderr={}", out.argv, out.code, out.stdout, out.stderr);
    let body = out.json();
    assert_eq!(body["ok"], json!(true), "{what}: {body}");
    body
}

#[track_caller]
fn assert_live_receipt(receipt: &Value, pane: &str, what: &str) {
    assert_eq!(receipt["live"], json!(true), "{what}: a send to a live, verified seat must be delivered live: {receipt}");
    assert_eq!(receipt["delivery"], json!("physical"), "{what}: {receipt}");
    assert_eq!(receipt["pane_id"].as_str(), Some(pane), "{what}: delivered to the wrong pane: {receipt}");
}

#[track_caller]
fn assert_own_team_key(leader: &Leader, what: &str) -> String {
    let team = leader.team();
    assert!(
        !team.is_empty(),
        "{what}: no team owns the launching terminal"
    );
    team
}

/// D1 shape: `leader-<prefix of the leader's own random leader_session_uuid>`.
#[track_caller]
fn assert_auto_leader_team(l1: &Leader, l2: &Leader) -> String {
    assert_eq!(l1.team(), "current", "D1: the first CLI-launched leader keeps `current`: {:?}", l1.env);
    let t2 = l2.team();
    assert_ne!(t2, "current",
        "D1: a second CLI-launched leader while `current` has a live owner must get its own team before its provider \
         spawns; both leaders bound to {t2:?}");
    let suffix = t2.strip_prefix("leader-").unwrap_or_else(|| panic!("D1: auto team must be `leader-<uuid_prefix>`, got {t2:?}"));
    assert!(suffix.len() >= 4 && suffix.chars().all(|c| c.is_ascii_hexdigit()),
        "D1: auto team must be `leader-<hex uuid prefix>`, got {t2:?}");
    assert_ne!(l2.uuid(), l1.uuid(),
        "D1: the second leader needs its own random leader_session_uuid (GraphEngineering: both shared {})", l1.uuid());
    assert!(l2.uuid().to_ascii_lowercase().starts_with(&suffix.to_ascii_lowercase()),
        "D1: auto team {t2:?} must be derived from the leader's own uuid {}", l2.uuid());
    t2
}

fn pi_extension_definition(leader: &Leader) -> (PathBuf, Value) {
    let path = PathBuf::from(leader.arg_after("-e").unwrap_or_else(|| panic!("pi leader argv must load a team extension: {:?}", leader.argv)));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read pi extension {}: {e}", path.display()));
    let line = text.lines().find(|l| l.contains("teamMcpDefinition") && l.contains('{'))
        .unwrap_or_else(|| panic!("pi extension carries no teamMcpDefinition: {}", path.display()));
    let start = line.find('{').unwrap();
    let end = line.rfind('}').unwrap();
    (path, serde_json::from_str(&line[start..=end]).expect("teamMcpDefinition JSON"))
}

/// A minimal newline-delimited JSON-RPC client for `team-agent mcp-server`.
struct Mcp {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next: u64,
}

impl Mcp {
    fn spawn(definition: &Value, leader: &Leader, cwd: &Path) -> Self {
        let rpc = cwd.join(format!("{}.sock", leader.pid));
        let listener = UnixListener::bind(&rpc).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut argv = vec![definition["command"].clone()];
        argv.extend(definition["args"].as_array().unwrap().iter().cloned());
        let mut request = json!({"argv":argv,"rpc":rpc});
        if definition["env"].is_object() {
            request["extra"] = definition["env"].clone();
        }
        leader.submit(request);
        let mut connected = None;
        assert!(wait_until("MCP child connected", SETTLE, || {
            connected = listener.accept().ok();
            connected.is_some()
        }));
        fs::remove_file(rpc).unwrap();
        let writer = connected.unwrap().0;
        writer.set_nonblocking(false).unwrap();
        writer
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let reader = BufReader::new(writer.try_clone().unwrap());
        let mut mcp = Self {
            writer,
            reader,
            next: 1,
        };
        mcp.call("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "mlai-red", "version": "0"}}));
        mcp.notify("notifications/initialized");
        mcp
    }
    fn notify(&mut self, method: &str) {
        let stdin = &mut self.writer;
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "method": method})).unwrap();
        stdin.flush().unwrap();
    }
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(
            &mut self.writer,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(
                self.reader.read_line(&mut line).unwrap(),
                0,
                "MCP ended at {method}"
            );
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == json!(id) {
                return frame;
            }
        }
    }
    /// tools/call → parsed JSON of the first text content block.
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let frame = self.call("tools/call", json!({"name": name, "arguments": arguments}));
        let text = frame.pointer("/result/content/0/text").and_then(Value::as_str)
            .unwrap_or_else(|| panic!("mcp {name}: no text result: {frame}"));
        serde_json::from_str(text).unwrap_or_else(|_| json!({"raw": text, "frame": frame}))
    }
}

/// All `%N` pane references at `pane_id`/`target`/`pane` keys anywhere in `value`.
fn pane_refs(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "pane_id" | "target" | "pane") {
                    if let Some(s) = v.as_str().filter(|s| s.starts_with('%')) {
                        out.insert(s.to_string());
                    }
                }
                pane_refs(v, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| pane_refs(v, out)),
        _ => {}
    }
}

fn descendants(root: u32) -> Vec<u32> {
    let out = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output().unwrap();
    let table: Vec<(u32, u32)> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| {
        let mut it = l.split_whitespace();
        Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
    }).collect();
    let mut found = vec![root];
    let mut i = 0;
    while i < found.len() {
        let parent = found[i];
        found.extend(table.iter().filter(|(_, pp)| *pp == parent).map(|(p, _)| *p));
        i += 1;
    }
    found
}

fn process_env_text(pid: u32) -> String {
    if let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) {
        return String::from_utf8_lossy(&raw).replace('\0', "\n");
    }
    let out = Command::new("ps").args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// GraphEngineering shape: L1 owns `current` and has a stopped seat; a peer leader then
/// creates a second team with an explicit `--team`, which becomes the top-level team.
fn peer_team_on_top(rig: &Rig) -> (Leader, Leader) {
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l1, "worker", Some("current")), "L1 start worker --team current");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    ok(&rig.as_leader(&l1, &["stop", "worker", "--team", "current", "--json"]), "L1 stop worker --team current");
    assert!(wait_until("worker pane gone after stop", SETTLE, || rig.agent_pane(&l1.socket, "current", "worker").is_none()),
        "fixture: stop must remove the worker pane");
    ok(&rig.start_fake(&l2, "t1", Some("morph")), "L2 start t1 --team morph");
    rig.wait_worker_ready(&l2.socket, "morph", "t1");
    (l1, l2)
}

/// Reactivate the stopped seat and return its live pane after the projection settles.
fn reactivate(rig: &Rig, l1: &Leader) -> Pane {
    ok(&rig.as_leader(l1, &["start", "worker", "--team", "current", "--json"]), "L1 reactivate worker --team current");
    rig.wait_worker_ready(&l1.socket, "current", "worker")
}

// ───────────────────────────── guards (must stay green) ─────────────────────────────

#[test]
fn g1_single_cli_pi_leader_keeps_current_and_bare_start_send_status_work() {
    let rig = Rig::new("g1");
    let l1 = rig.launch("pi", &[]);
    assert_eq!(assert_own_team_key(&l1, "G1"), "current", "single-leader workspaces keep team `current`");
    let started = ok(&rig.start_fake(&l1, "worker", None), "G1 bare start");
    assert_eq!(started["scope"]["team"], json!("current"), "{started}");
    let pane = rig.wait_worker_ready(&l1.socket, "current", "worker");
    let receipt = ok(&rig.as_leader(&l1, &["send", "--detail", "worker", "G1-TOKEN", "--json"]), "G1 bare send");
    assert_live_receipt(&receipt, &pane.id, "G1 bare send");
    assert_eq!(status_names(&rig.as_leader(&l1, &["status", "--json"])), BTreeSet::from(["worker".to_string()]));
}

#[test]
fn g2_stored_only_json_receipt_contract_is_unchanged() {
    let rig = Rig::new("g2");
    let l1 = rig.launch("pi", &[]);
    ok(&rig.start_fake(&l1, "worker", None), "G2 start");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    ok(&rig.as_leader(&l1, &["stop", "worker", "--json"]), "G2 stop");
    let out = rig.as_leader(&l1, &["send", "--detail", "worker", "G2-STORED", "--json"]);
    let receipt = ok(&out, "K1: a persisted-but-undelivered send keeps exit 0 / ok:true");
    assert_eq!(receipt["status"], json!("stored"), "{receipt}");
    assert_eq!(receipt["stored"], json!(true), "{receipt}");
    assert_eq!(receipt["live"], json!(false), "{receipt}");
    assert!(receipt["delivery_error"].as_str().is_some_and(|s| !s.is_empty()), "K1 keeps delivery_error: {receipt}");
}

#[test]
fn g3_worker_pane_bare_start_is_refused_and_creates_nothing() {
    let rig = Rig::new("g3");
    let l1 = rig.launch("pi", &[]);
    ok(&rig.start_fake(&l1, "worker", None), "G3 start");
    let pane = rig.wait_worker_ready(&l1.socket, "current", "worker");
    let mut env = rig.base_env();
    for (k, v) in [
        ("TMUX", format!("{},0,0", l1.socket)), ("TMUX_PANE", pane.id.clone()),
        ("TEAM_AGENT_ID", "worker".into()), ("TEAM_AGENT_AGENT_ID", "worker".into()),
        ("TEAM_AGENT_OWNER_TEAM_ID", "current".into()), ("TEAM_AGENT_WORKSPACE", rig.ws.display().to_string()),
        ("TEAM_AGENT_CALLER_PROVIDER", "fake".into()), ("TEAM_AGENT_CALLER_PANE_ID", pane.id.clone()),
        ("TEAM_AGENT_CALLER_TMUX_ENDPOINT", l1.socket.clone()),
    ] {
        env.insert(k.into(), v);
    }
    let mut args = vec!["start", "helper"];
    args.extend_from_slice(FAKE);
    args.push("--json");
    let out = rig.ta_in(&rig.ws, &env, &args);
    assert!(out.refused(), "D2: a worker pane's bare `start` must be refused: {out:?}");
    assert!(!agents_everywhere(&rig.state()).contains("helper"), "D2: refused start must not admit a seat: {}", rig.state());
    assert!(rig.panes(&l1.socket).iter().all(|p| p.window != "helper"), "D2: refused start must not spawn a window");
}

#[test]
fn g4_external_shell_selects_the_only_alive_team_and_refuses_ambiguity_with_team_choices() {
    let rig = Rig::new("g4");
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l1, "worker", Some("current")), "G4 L1 start");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    ok(&rig.start_fake(&l2, "t1", Some("morph")), "G4 L2 start --team morph");
    rig.wait_worker_ready(&l2.socket, "morph", "t1");
    let mut args = vec!["start", "plainx"];
    args.extend_from_slice(FAKE);
    args.push("--json");
    let out = rig.plain(&args);
    let text = out.all();
    assert!(out.refused(), "D2: plain-shell bare start with 2+ alive teams must refuse: {out:?}");
    assert!(text.contains("--team") && text.contains("current") && text.contains("morph"),
        "D2: the ambiguity refusal must list the `--team <key>` choices: {text}");
    assert!(!agents_everywhere(&rig.state()).contains("plainx"), "D2: ambiguity refusal must not admit a seat");
}

#[test]
fn g5_explicit_team_owned_by_a_live_peer_leader_is_refused_for_start_and_stop() {
    let rig = Rig::new("g5");
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l2, "t1", Some("morph")), "G5 L2 start --team morph");
    let t1 = rig.wait_worker_ready(&l2.socket, "morph", "t1");
    let start = rig.start_fake(&l1, "intruder", Some("morph"));
    assert!(start.refused(), "D3: L1 must not start a seat in a team owned by live L2: {start:?}");
    assert!(!agents_everywhere(&rig.state()).contains("intruder"), "D3: {}", rig.state());
    let stop = rig.as_leader(&l1, &["stop", "t1", "--team", "morph", "--json"]);
    assert!(stop.refused(), "D3: L1 must not stop a seat in a team owned by live L2: {stop:?}");
    assert!(rig.pane_alive(&l2.socket, &t1.id), "D3: the peer's seat must stay alive");
}

// ───────────────────────────── RED: launch, identity, discovery ─────────────────────────────

#[test]
fn r01_second_cli_pi_leader_gets_its_own_leader_team_and_uuid_before_provider_spawn() {
    let rig = Rig::new("r01");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    let (ext1, _) = pi_extension_definition(&l1);
    let (ext2, _) = pi_extension_definition(&l2);
    assert!(ext1.ends_with(".team/runtime/pi/current/leader/team-mcp.ts"), "L1 extension: {}", ext1.display());
    assert!(ext2.ends_with(format!(".team/runtime/pi/{t2}/leader/team-mcp.ts")),
        "K2: L2 must load its own team's extension, not `current`'s: {}", ext2.display());
    let state = rig.state();
    assert_eq!(state.pointer("/teams/current/team_owner/pane_id").and_then(Value::as_str), Some(l1.pane.as_str()),
        "L1 keeps ownership of current: {}", state["teams"]["current"]["team_owner"]);
    assert_eq!(state.pointer(&format!("/teams/{t2}/team_owner/pane_id")).and_then(Value::as_str), Some(l2.pane.as_str()),
        "D1: L2 owns its auto team: {}", state["teams"]);
    let refused: Vec<Value> = rig.events().into_iter()
        .filter(|e| e["event"] == "leader_receiver.claim_refused" && e["new_pane_id"].as_str() == Some(l2.pane.as_str())).collect();
    assert!(refused.is_empty(), "D1: launching a second leader is not a refused claim: {refused:?}");
}

#[test]
fn r02_leaders_json_lists_each_live_leader_with_physical_locators_and_never_the_nonce() {
    let rig = Rig::new("r02");
    let (l1, l2) = rig.dual_pi();
    let (out, entries) = rig.leaders();
    assert!(!out.stdout.contains("binding_nonce"), "K4: leaders output must never expose binding_nonce: {}", out.stdout);
    let live: Vec<&Value> = entries.iter().filter(|e| e["status"] == "LIVE").collect();
    assert_eq!(live.len(), 2, "K4: both live leaders of the workspace must be listed LIVE: {entries:?}");
    let keys: BTreeSet<&str> = live.iter().filter_map(|e| e["team_key"].as_str()).collect();
    assert_eq!(keys.len(), 2, "K4: the two leaders are distinguished by distinct team keys: {entries:?}");
    for leader in [&l1, &l2] {
        let entry = live.iter().find(|e| e["pane_id"].as_str() == Some(leader.pane.as_str()))
            .unwrap_or_else(|| panic!("K4: no LIVE entry carries pane_id {} : {entries:?}", leader.pane));
        assert_eq!(entry["provider"].as_str(), Some(leader.provider.as_str()), "K4 provider: {entry}");
        assert_eq!(entry["leader_session_uuid"].as_str(), Some(leader.uuid().as_str()), "K4 uuid: {entry}");
        let endpoint = entry["tmux_endpoint"].as_str().unwrap_or_else(|| panic!("K4 tmux_endpoint missing: {entry}"));
        assert_eq!(fs::canonicalize(endpoint).ok(), fs::canonicalize(&leader.socket).ok(), "K4 endpoint: {entry}");
        assert_eq!(entry["team_key"].as_str(), Some(leader.team().as_str()), "K4 team: {entry}");
        let hint = format!("{}::{}/leader", rig.ws.display(), leader.team());
        assert!(entry["send_hint"].as_str().is_some_and(|h| h.contains(&hint)), "K4 qualified send_hint {hint}: {entry}");
    }
}

#[test]
fn r03_same_name_worker_started_bare_by_each_leader_is_two_isolated_seats() {
    let rig = Rig::new("r03");
    let (l1, l2) = rig.dual_pi();
    let s1 = ok(&rig.start_fake(&l1, "worker", None), "L1 bare start worker");
    let s2 = ok(&rig.start_fake(&l2, "worker", None), "L2 bare start worker");
    assert_eq!(s1["scope"]["team"], json!("current"), "{s1}");
    let t2 = assert_auto_leader_team(&l1, &l2);
    assert_eq!(s2["scope"]["team"].as_str(), Some(t2.as_str()),
        "D1/D4: L2's bare start belongs to L2's team (GraphEngineering: `already_running` = L1's worker): {s2}");
    assert_ne!(s2["status"], json!("already_running"), "L2 must not see L1's seat as its own: {s2}");
    let p1 = rig.wait_worker_ready(&l1.socket, "current", "worker");
    let p2 = rig.wait_worker_ready(&l2.socket, &t2, "worker");
    assert_ne!(p1.id, p2.id, "two seats, two panes");
    assert_ne!(p1.session, p2.session, "each team has its own worker session");
    assert_eq!(rig.row("current", "worker")["pane_id"].as_str(), Some(p1.id.as_str()), "state current/worker");
    assert_eq!(rig.row(&t2, "worker")["pane_id"].as_str(), Some(p2.id.as_str()), "state {t2}/worker");
}

#[test]
fn r04_bare_status_and_unscoped_names_are_scoped_to_the_calling_leader() {
    let rig = Rig::new("r04");
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l1, "worker", None), "L1 bare start worker");
    ok(&rig.start_fake(&l2, "bravo", None), "L2 bare start bravo (GraphEngineering: owner gate refused)");
    assert_eq!(status_names(&rig.as_leader(&l1, &["status", "--json"])), BTreeSet::from(["worker".to_string()]),
        "D4: L1's bare status lists only L1's team");
    assert_eq!(status_names(&rig.as_leader(&l2, &["status", "--json"])), BTreeSet::from(["bravo".to_string()]),
        "D4: L2's bare status lists only L2's team");
    let leak = rig.as_leader(&l1, &["send", "bravo", "R04-LEAK-TOKEN", "--json"]);
    assert!(leak.refused(), "D4: an unscoped peer-only name must be refused inside L1: {leak:?}");
    assert!(!all_inbox_text(&rig.ws).contains("R04-LEAK-TOKEN"), "D4: the refused send must not be stored anywhere");
}

#[test]
fn r05_bare_cli_send_from_each_leader_reaches_only_its_own_same_name_worker() {
    let rig = Rig::new("r05");
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l1, "worker", None), "L1 start");
    ok(&rig.start_fake(&l2, "worker", None), "L2 start");
    let t2 = assert_own_team_key(&l2, "R05");
    let p1 = rig.wait_worker_ready(&l1.socket, "current", "worker");
    let p2 = rig.wait_worker_ready(&l2.socket, &t2, "worker");
    assert_ne!(p1.id, p2.id, "precondition: two isolated worker seats");
    let r1 = ok(&rig.as_leader(&l1, &["send", "--detail", "worker", "R05-L1-TOKEN", "--json"]), "L1 send");
    let r2 = ok(&rig.as_leader(&l2, &["send", "--detail", "worker", "R05-L2-TOKEN", "--json"]), "L2 send");
    assert_live_receipt(&r1, &p1.id, "L1 → its worker");
    assert_live_receipt(&r2, &p2.id, "L2 → its worker");
    assert!(wait_until("tokens rendered", SETTLE, || rig.pane_text(&l1.socket, &p1.id).contains("R05-L1-TOKEN")
        && rig.pane_text(&l2.socket, &p2.id).contains("R05-L2-TOKEN")), "both workers receive their own token");
    assert!(!rig.pane_text(&l1.socket, &p1.id).contains("R05-L2-TOKEN"), "L2's message leaked into L1's worker");
    assert!(!rig.pane_text(&l2.socket, &p2.id).contains("R05-L1-TOKEN"), "L1's message leaked into L2's worker");
}

#[test]
fn managed_leader_bare_mcp_send_matches_scoped_cli_with_a_same_named_current_worker() {
    let rig = Rig::new("599");
    let (current, named) = rig.dual_pi();
    let team = assert_auto_leader_team(&current, &named);
    ok(&rig.start_fake(&named, "worker", None), "named worker");
    ok(&rig.start_fake(&current, "worker", None), "current worker");
    let own = rig.wait_worker_ready(&named.socket, &team, "worker");
    let peer = rig.wait_worker_ready(&current.socket, "current", "worker");
    assert_ne!(own.id, peer.id);
    assert_eq!(rig.state()["active_team_key"], "current", "fixture: launch team is not active");

    let control = ok(&rig.plain(&["send", "--detail", "worker", "CLI-599", "--team", &team, "--json"]), "scoped send");
    assert_live_receipt(&control, &own.id, "scoped CLI");
    let (_, definition) = pi_extension_definition(&named);
    let mut mcp = Mcp::spawn(&definition, &named, &rig.ws);
    let status = mcp.tool("get_team_status", json!({}));
    assert_eq!(status["team_key"], team, "{status}");
    assert_eq!(status["teams"][&team]["agents"]["worker"]["pane_id"], own.id);
    assert!(status["teams"].get("current").is_none());
    let sent = mcp.tool("send_message", json!({"to": "worker", "content": "MCP-599"}));
    assert_live_receipt(&sent, &own.id, "unqualified MCP");

    for token in ["CLI-599", "MCP-599"] {
        assert!(inbox_text(&rig.ws, &team, "worker").contains(token));
        assert!(!inbox_text(&rig.ws, "current", "worker").contains(token));
        assert!(wait_until(token, SETTLE, || rig.pane_text(&named.socket, &own.id).contains(token)));
        assert!(!rig.pane_text(&current.socket, &peer.id).contains(token));
    }
}

#[test]
fn r06_each_pi_leader_mcp_binding_is_scoped_to_its_own_team() {
    let rig = Rig::new("r06");
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l1, "worker", None), "L1 start");
    ok(&rig.start_fake(&l2, "bravo", None), "L2 start");
    assert_auto_leader_team(&l1, &l2);
    for (leader, peer, own_agent, peer_agent) in [(&l1, &l2, "worker", "bravo"), (&l2, &l1, "bravo", "worker")] {
        let team = assert_own_team_key(leader, "R06");
        let (path, definition) = pi_extension_definition(leader);
        assert!(
            path.to_string_lossy()
                .contains(&format!("/.team/runtime/pi/{team}/leader/")),
            "K2: {} loads a per-team extension: {}",
            leader.pane,
            path.display()
        );
        assert!(
            !definition["env"].to_string().contains("TEAM_AGENT_"),
            "MCP config leaked identity: {definition}"
        );
        let pane = rig.wait_worker_ready(&leader.socket, &team, own_agent);
        let mut mcp = Mcp::spawn(&definition, leader, &rig.ws);
        let status = mcp.tool("get_team_status", json!({}));
        let roster: BTreeSet<String> = status["agents"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
        assert_eq!(roster, BTreeSet::from([own_agent.to_string()]), "D4: MCP get_team_status of {team}: {status}");
        let sent = mcp.tool("send_message", json!({"to": own_agent, "content": format!("R06-{team}-TOKEN")}));
        assert_live_receipt(&sent, &pane.id, &format!("MCP send_message from {team}"));
        let token = format!("R06-LEAK-FROM-{team}");
        let leak = mcp.tool("send_message", json!({"to": peer_agent, "content": token}));
        assert!(leak["ok"] != json!(true), "D4: MCP send to a peer-only name must be refused: {leak}");
        assert!(!inbox_text(&rig.ws, &peer.team(), peer_agent).contains(&token),
            "D4: a refused MCP send must never reach the peer seat's inbox");
    }
}

#[test]
fn r07_poisoned_terminal_and_tmux_global_env_cannot_pull_the_second_leader_into_the_first_team() {
    let rig = Rig::new("r07");
    let l1 = rig.launch("pi", &[]);
    let poison = [
        ("TEAM_AGENT_TEAM_ID", "current"), ("TEAM_AGENT_OWNER_TEAM_ID", "current"),
        ("TEAM_AGENT_LEADER_SESSION_UUID", l1.uuid().leak() as &str),
        ("PI_SESSION_FILE", POISON_SESSION_FILE), ("PI_SESSION_ID", POISON_SESSION_ID), ("PI_MODEL", POISON_MODEL),
    ];
    for (k, v) in poison {
        let out = Command::new(&rig.tmux).args(["-S", &l1.socket, "set-environment", "-g", k, v]).output().unwrap();
        assert!(out.status.success(), "fixture: poison tmux global env: {out:?}");
    }
    let l2 = rig.launch("pi", &poison);
    assert_auto_leader_team(&l1, &l2);
    for (k, v) in [("PI_SESSION_FILE", POISON_SESSION_FILE), ("PI_SESSION_ID", POISON_SESSION_ID), ("PI_MODEL", POISON_MODEL)] {
        assert_ne!(l2.env.get(k).map(String::as_str), Some(v), "K2: inherited {k} must be scrubbed from the leader provider env");
    }
    assert!(!l2.env.contains_key("TEAM_AGENT_OWNER_TEAM_ID"));
    let (_, definition) = pi_extension_definition(&l2);
    assert!(
        !definition["env"].to_string().contains("TEAM_AGENT_"),
        "MCP config leaked identity: {definition}"
    );
}

#[test]
fn r08_external_qualified_leader_address_reaches_exactly_that_leaders_team() {
    let rig = Rig::new("r08");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    let qualified = format!("{}::{t2}/leader", rig.ws.display());
    ok(&rig.plain(&["send", &qualified, "R08-QUALIFIED-T2", "--json"]), "D4: external qualified send to L2");
    ok(&rig.plain(&["send", "leader", "R08-SCOPED-T2", "--workspace", rig.ws.to_str().unwrap(), "--team", &t2, "--json"]),
        "D4: external --workspace/--team send to L2");
    let current = format!("{}::current/leader", rig.ws.display());
    ok(&rig.plain(&["send", &current, "R08-QUALIFIED-CURRENT", "--json"]), "D4: external qualified send to L1");
    let t2_inbox = inbox_text(&rig.ws, &t2, "leader");
    let current_inbox = inbox_text(&rig.ws, "current", "leader");
    assert!(t2_inbox.contains("R08-QUALIFIED-T2") && t2_inbox.contains("R08-SCOPED-T2"), "L2's leader inbox: {t2_inbox}");
    assert!(!current_inbox.contains("R08-QUALIFIED-T2") && !current_inbox.contains("R08-SCOPED-T2"), "L1 got L2's mail");
    assert!(current_inbox.contains("R08-QUALIFIED-CURRENT") && !t2_inbox.contains("R08-QUALIFIED-CURRENT"), "L1's mail");
}

#[test]
fn r09_qualified_leader_address_and_live_status_survive_a_current_team_in_another_workspace() {
    let rig = Rig::new("r09");
    let l1 = rig.launch("pi", &[]);
    let other = rig.workspace("ws2");
    let _other_leader = rig.launch_in(&other, "pi", &[]);
    let (_, entries) = rig.leaders();
    let entry = entries.iter().find(|e| e["team_key"] == "current")
        .unwrap_or_else(|| panic!("M1.9: this workspace's leader must be listed: {entries:?}"));
    assert_eq!(entry["status"], json!("LIVE"),
        "M1.9: a live leader stays LIVE when another workspace also has `current` (GraphEngineering: AMBIGUOUS): {entry}");
    let qualified = format!("{}::current/leader", rig.ws.display());
    ok(&rig.plain(&["send", &qualified, "R09-QUALIFIED", "--json"]), "M1.9 qualified send");
    assert!(inbox_text(&rig.ws, "current", "leader").contains("R09-QUALIFIED"), "qualified send must land in this workspace");
    assert!(!inbox_text(&other, "current", "leader").contains("R09-QUALIFIED"), "qualified send leaked to the other workspace");
    let _ = l1;
}

#[test]
fn r10_inside_a_leader_bare_commands_stay_on_its_own_team_when_a_peer_team_is_alive() {
    let rig = Rig::new("r10");
    let (l1, l2) = rig.dual_pi();
    ok(&rig.start_fake(&l1, "worker", None), "L1 bare start worker");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    ok(&rig.start_fake(&l2, "t1", Some("morph")), "L2 start t1 --team morph");
    rig.wait_worker_ready(&l2.socket, "morph", "t1");
    let status = rig.as_leader(&l1, &["status", "--json"]);
    assert_eq!(status.code, 0, "D4: L1's bare status must not fail with multiple alive teams: {status:?}");
    assert_eq!(status_names(&status), BTreeSet::from(["worker".to_string()]), "D4: L1 sees only its own team");
    let stop = rig.as_leader(&l1, &["stop", "worker", "--json"]);
    ok(&stop, "D4: L1's bare stop targets its own team (GraphEngineering: owner gate of the peer team)");
    assert!(wait_until("L1 worker stopped", SETTLE, || rig.agent_pane(&l1.socket, "current", "worker").is_none()), "stopped");
    let start = ok(&rig.start_fake(&l1, "worker", None), "D4: L1's bare start targets its own team");
    assert_eq!(start["scope"]["team"], json!("current"), "{start}");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    assert!(rig.agent_pane(&l2.socket, "morph", "t1").is_some(), "the peer team is untouched");
}

#[test]
fn g6_dead_provider_shell_is_not_listed_as_a_live_leader() {
    let rig = Rig::new("r11");
    let l1 = rig.launch("pi", &[]);
    // An attached launcher owns teardown on provider exit. Detach first so
    // the real keepalive shell, not an asynchronous window close, is observed.
    assert!(wait_until("managed client attached", SETTLE, || {
        Command::new(&rig.tmux)
            .args(["-S", &l1.socket, "list-clients"])
            .output()
            .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
    }));
    assert!(Command::new(&rig.tmux)
        .args(["-S", &l1.socket, "detach-client"])
        .status()
        .unwrap()
        .success());
    assert!(wait_until("launcher detached", SETTLE, || {
        rig.clients.lock().unwrap()[0]
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    }));
    let (_, before) = rig.leaders();
    assert!(before.iter().any(|e| e["status"] == "LIVE"), "precondition: live leader listed: {before:?}");
    rig.kill_provider(&l1);
    assert!(rig.pane_alive(&l1.socket, &l1.pane), "fixture: the provider-exited keepalive shell keeps the pane (GraphEngineering %100)");
    let (out, entries) = rig.leaders();
    assert!(rig.pane_alive(&l1.socket, &l1.pane));
    assert!(entries.iter().all(|e| e["status"] != "LIVE"),
        "K4: a pane whose provider exited is not a live leader: {}", out.stdout);
}

#[test]
fn r12_bare_relaunch_after_a_leader_exit_allocates_a_new_team_and_never_hijacks_the_old_one() {
    let rig = Rig::new("r12");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    let owner_before = rig.state()["teams"][&t2]["team_owner"].clone();
    rig.kill_provider(&l2);
    let l3 = rig.launch("pi", &[]);
    let t3 = l3.team();
    assert!(t3 != t2 && t3 != "current" && t3.starts_with("leader-"),
        "D5: a bare relaunch is a new leader instance with a new team; got {t3:?} (old {t2:?})");
    assert_eq!(rig.state()["teams"][&t2]["team_owner"], owner_before, "D5: the exited leader's team is not hijacked");
    assert_eq!(rig.state().pointer("/teams/current/team_owner/pane_id").and_then(Value::as_str), Some(l1.pane.as_str()),
        "L1 still owns current");
}

// ───────────────────────────── RED: state integrity (GraphEngineering replay) ─────────────────────────────

#[test]
fn r13_reactivating_a_stopped_seat_survives_a_peer_team_becoming_top_level() {
    let rig = Rig::new("r13");
    let (l1, _l2) = peer_team_on_top(&rig);
    let pane = reactivate(&rig, &l1);
    let settled = wait_until("state row converges", SETTLE, || {
        let row = rig.row("current", "worker");
        row["status"] == "running" && row["pane_id"].as_str() == Some(pane.id.as_str())
    });
    let row = rig.row("current", "worker");
    assert!(settled && row["explicit_stop"] != json!(true),
        "persist authority: the reactivated seat must be running on {} in teams.current (GraphEngineering: reverted to \
         stopped/explicit_stop by the top-level peer team): {row}", pane.id);
    if let Some(seat) = rig.seat_endpoint("current", "worker") {
        assert_eq!(seat, pane.id, "station seat and state.json must agree");
    }
    let receipt = ok(&rig.as_leader(&l1, &["send", "--detail", "worker", "R13-AFTER-REACTIVATE", "--team", "current", "--json"]), "send");
    assert_live_receipt(&receipt, &pane.id, "send after reactivation (GraphEngineering: recipient_not_running)");
}

#[test]
fn r14_second_start_of_a_running_seat_is_a_no_op_and_never_orphan_kills_it() {
    let rig = Rig::new("r14");
    let (l1, _l2) = peer_team_on_top(&rig);
    let pane = reactivate(&rig, &l1);
    let mark = rig.events().len();
    let again = ok(&rig.as_leader(&l1, &["start", "worker", "--team", "current", "--json"]), "second start");
    std::thread::sleep(Duration::from_secs(2));
    let kills: Vec<Value> = rig.events().into_iter().skip(mark)
        .filter(|e| e["event"] == "start_agent.orphan_stop" && e["agent_id"] == "worker").collect();
    assert!(kills.is_empty(), "a running, seat-bound pane is never an orphan: {kills:?} receipt={again}");
    assert!(rig.pane_alive(&l1.socket, &pane.id), "the live worker pane {} must survive a repeated start", pane.id);
    assert_eq!(rig.agent_pane(&l1.socket, "current", "worker").map(|p| p.id), Some(pane.id.clone()), "no replacement pane");
}

#[test]
fn r15_restart_rebinds_state_seat_and_receipt_to_the_new_pane_while_a_peer_team_is_top_level() {
    let rig = Rig::new("r15");
    let (l1, _l2) = peer_team_on_top(&rig);
    let old = reactivate(&rig, &l1);
    let out = rig.as_leader(&l1, &["restart", "worker", "--team", "current", "--json"]);
    let receipt = ok(&out, "restart worker --team current (GraphEngineering shape: state save conflict)");
    let new = rig.wait_worker_ready(&l1.socket, "current", "worker");
    assert!(wait_until("state row rebinds", SETTLE, || rig.row("current", "worker")["pane_id"].as_str() == Some(new.id.as_str())),
        "state must name the new pane {}: {}", new.id, rig.row("current", "worker"));
    if let Some(seat) = rig.seat_endpoint("current", "worker") {
        assert_eq!(seat, new.id, "station seat must name the new pane");
    }
    let mut refs = BTreeSet::new();
    pane_refs(&receipt, &mut refs);
    refs.remove(&old.id);
    assert!(refs.iter().all(|p| p == &new.id) || refs.is_empty(),
        "every pane the restart receipt reports as current must be the new live pane {}: {refs:?} {receipt}", new.id);
}

#[test]
fn r16_split_brain_projection_is_repaired_by_start_without_replaying_stored_history() {
    let rig = Rig::new("r16");
    let l1 = rig.launch("pi", &[]);
    ok(&rig.start_fake(&l1, "worker", Some("current")), "start");
    let pane = rig.wait_worker_ready(&l1.socket, "current", "worker");
    // GraphEngineering projection: the live seat-bound pane exists, state.json says stopped.
    let path = rig.ws.join(".team/runtime/state.json");
    let mut state = rig.state();
    assert!(state.pointer("/teams/current/agents/worker").is_some(), "fixture: worker row present: {state}");
    for pointer in ["/teams/current/agents/worker", "/agents/worker"] {
        if let Some(row) = state.pointer_mut(pointer).and_then(Value::as_object_mut) {
            row.insert("status".into(), json!("stopped"));
            row.insert("explicit_stop".into(), json!(true));
            row.remove("pane_id");
            row.remove("pane_pid");
        }
    }
    fs::write(&path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    let old = rig.as_leader(&l1, &["send", "worker", "R16-OLD-HISTORY", "--team", "current", "--json"]).json();
    let repaired = rig.as_leader(&l1, &["start", "worker", "--team", "current", "--json"]);
    ok(&repaired, "D6: start repairs the split-brain projection");
    assert!(rig.pane_alive(&l1.socket, &pane.id), "D6: repair must not kill the live seat-bound pane {}: {repaired:?}", pane.id);
    assert!(wait_until("row repaired", SETTLE, || {
        let row = rig.row("current", "worker");
        row["status"] == "running" && row["pane_id"].as_str() == Some(pane.id.as_str())
    }), "D6: state.json must re-sync to the live pane {}: {}", pane.id, rig.row("current", "worker"));
    let new = ok(&rig.as_leader(&l1, &["send", "--detail", "worker", "R16-NEW", "--team", "current", "--json"]), "send after repair");
    assert_live_receipt(&new, &pane.id, "D6: subsequent sends deliver live");
    if old["live"] != json!(true) {
        std::thread::sleep(Duration::from_secs(2));
        assert!(!rig.pane_text(&l1.socket, &pane.id).contains("R16-OLD-HISTORY"),
            "D6: stored-only history must not be auto-replayed into the pane");
    }
}

#[test]
fn r17_stored_only_human_receipt_says_not_delivered_live_with_next_action() {
    let rig = Rig::new("r17");
    let l1 = rig.launch("pi", &[]);
    ok(&rig.start_fake(&l1, "worker", None), "start");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    ok(&rig.as_leader(&l1, &["stop", "worker", "--json"]), "stop");
    let out = rig.as_leader(&l1, &["send", "worker", "R17-STORED"]);
    assert_eq!(out.code, 0, "K1: exit code stays 0: {out:?}");
    assert!(out.all().contains(NOT_LIVE_PHRASE), "K1: human output must say `{NOT_LIVE_PHRASE}`: {}", out.all());
    assert!(out.all().contains("Next Action"), "K1: human output must carry a Next Action line: {}", out.all());
}

#[test]
fn r18_bypass_seat_spec_source_path_stays_in_its_own_team_while_a_peer_team_is_top_level() {
    let rig = Rig::new("r18");
    let (l1, _l2) = peer_team_on_top(&rig);
    ok(&rig.as_leader(&l1, &["start", "byp", "--team", "current", "--provider", "fake", "--model", "fake", "--bypass", "true", "--json"]),
        "start bypass seat in current");
    rig.wait_worker_ready(&l1.socket, "current", "byp");
    let paths: Vec<String> = rig.events().into_iter()
        .filter(|e| e["event"] == "worker.spawn_dangerously_skip_permissions" && e["agent_id"] == "byp")
        .filter_map(|e| e["spec_source_path"].as_str().map(str::to_string)).collect();
    assert!(!paths.is_empty(), "precondition: bypass audit event present");
    assert!(paths.iter().all(|p| !p.contains("/start-source/morph/") && (p.is_empty() || p.contains("/current/"))),
        "M2.9: a seat of team current must never cite the peer team's start-source: {paths:?}");
}

// ───────────────────────────── RED: provider launch isolation (K2) ─────────────────────────────

fn mcp_config_servers(raw: &str) -> Value {
    let text = if raw.trim_start().starts_with('{') { raw.to_string() } else {
        fs::read_to_string(raw).unwrap_or_else(|e| panic!("--mcp-config {raw}: {e}"))
    };
    serde_json::from_str::<Value>(&text).expect("mcp config JSON")["mcpServers"].clone()
}

#[test]
fn r19_claude_cli_leader_gets_a_per_launch_team_mcp_config_and_no_shared_config_write() {
    let rig = Rig::new("r19");
    let l1 = rig.launch("pi", &[]);
    let l2 = rig.launch("claude", &[]);
    let t2 = assert_auto_leader_team(&l1, &l2);
    let raw = l2.arg_after("--mcp-config")
        .unwrap_or_else(|| panic!("K2: a claude leader needs a per-launch --mcp-config: {:?}", l2.argv));
    let servers = mcp_config_servers(&raw);
    let bound = servers.as_object().into_iter().flatten().any(|(_, s)| {
        !s["env"].to_string().contains("TEAM_AGENT_")
            && s["args"].as_array().is_some_and(|a| a.iter().any(|x| x == "mcp-server"))
    });
    assert!(bound, "K2: the per-launch config binds team {t2} to `team-agent mcp-server`: {servers}");
    assert!(!rig.ws.join(".mcp.json").exists(), "K2: no project-scope MCP file may be written");
    let claude_json = rig.home.join(".claude.json");
    assert!(!fs::read_to_string(&claude_json).unwrap_or_default().contains("TEAM_AGENT_OWNER_TEAM_ID"),
        "K2: ~/.claude.json must not carry a shared team binding");
}

#[test]
fn r20_codex_cli_leader_gets_a_per_launch_team_mcp_override_and_no_global_config_write() {
    let rig = Rig::new("r20");
    let l1 = rig.launch("pi", &[]);
    let l2 = rig.launch("codex", &[]);
    let t2 = assert_auto_leader_team(&l1, &l2);
    let overrides: Vec<&String> = l2
        .argv
        .windows(2)
        .filter(|w| w[0] == "-c")
        .map(|w| &w[1])
        .collect();
    assert!(
        overrides.iter().any(|o| o.starts_with("mcp_servers.")),
        "K2: codex needs a per-launch mcp_servers override: {:?}",
        l2.argv
    );
    let joined = overrides
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("mcp-server") && !joined.contains("TEAM_AGENT_OWNER_TEAM_ID"),
        "K2: {t2} override must launch MCP without identity: {joined}"
    );
    let config = rig.home.join(".codex/config.toml");
    assert!(!fs::read_to_string(&config).unwrap_or_default().contains("TEAM_AGENT_OWNER_TEAM_ID"),
        "K2: ~/.codex/config.toml must not carry a shared team binding");
}

// Apply the public Codex shell-environment policy to the actual launched
// provider's environment. Replaying that environment unchanged (as for Pi)
// would hide the loss of the caller's terminal at the tool boundary.
fn codex_tool_env(leader: &Leader) -> Env {
    let probe = r#"
import fnmatch, json, os, sys, tomllib
argv = json.loads(sys.argv[1])
policy = {}
for option, arg in zip(argv, argv[1:]):
    if option not in ('-c', '--config') or not arg.startswith('shell_environment_policy'):
        continue
    key, value = arg.split('=', 1)
    try:
        value = tomllib.loads('value=' + value)['value']
    except tomllib.TOMLDecodeError:
        pass  # Codex treats an unquoted string as a literal.
    parts = key.split('.')[1:]
    if not parts:
        policy = value
    elif len(parts) == 1:
        policy[parts[0]] = value
    else:
        policy.setdefault(parts[0], {})[parts[1]] = value
inherit = policy.get('inherit', 'core')
core = {'HOME', 'PATH', 'USER', 'LOGNAME', 'SHELL'}
env = {k:v for k,v in os.environ.items() if inherit == 'all' or (inherit == 'core' and k in core)}
def matches(key, globs):
    return any(fnmatch.fnmatchcase(key.upper(), pat.upper()) for pat in globs)
if not policy.get('ignore_default_excludes'):
    env = {k:v for k,v in env.items() if not matches(k, ['*KEY*','*SECRET*','*TOKEN*'])}
env = {k:v for k,v in env.items() if not matches(k, policy.get('exclude', []))}
env.update(policy.get('set', {}))
only = policy.get('include_only', [])
print(json.dumps({k:v for k,v in env.items() if not only or matches(k, only)}))
"#;
    let out = Command::new(which("python3")).env_clear().envs(&leader.env)
        .args(["-I", "-c", probe]).arg(serde_json::to_string(&leader.argv).unwrap()).output().unwrap();
    assert!(out.status.success(), "shell policy fixture: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn check_codex_native_shell(external: bool) {
    let rig = Rig::new(if external { "cx-ext" } else { "cx-own" });

    let dirs = ["TMPDIR", "TEAM_AGENT_AGENDA_RUNTIME_DIR", "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR", "CODEX_HOME", "CODEX_SQLITE_HOME", "CODEX_LOG_DIR"];
    let locations = dirs.map(|key| {
        let path = rig.root.join(key);
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        path.display().to_string()
    });
    let wrapper_config = rig.home.join("wrapper-config");
    fs::write(&wrapper_config, "configuration-sentinel").unwrap();
    let mut extra: Vec<_> = dirs.into_iter().zip(locations.iter().map(String::as_str)).collect();
    let excluded = [
        ("TEAM_AGENT_CALLER_PROVIDER", "pi"), ("TEAM_AGENT_CALLER_PANE_ID", "%9999"),
        ("TEAM_AGENT_CALLER_TMUX_ENDPOINT", "/unrelated/socket"), ("TEAM_AGENT_ID", "not-leader"),
        ("TEAM_AGENT_OWNER_TEAM_ID", "unrelated"), ("TEAM_AGENT_AGENT_ID", "unrelated"),
        ("UNRELATED_PRIVATE_VALUE", "must-not-be-forwarded"), ("UNRELATED_API_TOKEN", "credential-sentinel"),
    ];
    extra.extend(excluded);
    extra.push(("TEAM_AGENT_MACHINE_FINGERPRINT", "fixture-host"));
    extra.push(("CODEX_PROXY_ENV", wrapper_config.to_str().unwrap()));
    let leader = rig.launch_cli(&rig.ws, "codex", &extra, external);
    let env = codex_tool_env(&leader);
    assert_eq!(leader.team(), "current");
    for key in [
        "TEAM_AGENT_TEAM_ID",
        "TEAM_AGENT_WORKSPACE",
        "TEAM_AGENT_LEADER_PROVIDER",
        "TEAM_AGENT_LEADER_SESSION_UUID",
        "TEAM_AGENT_MACHINE_FINGERPRINT",
    ] {
        assert!(
            !leader.env.contains_key(key) && !env.contains_key(key),
            "Codex identity leak: {key}"
        );
    }
    assert_eq!(leader.socket == rig.outer.to_str().unwrap(), external);
    assert!(!leader.argv.iter().any(|arg| arg.contains("must-not-be-forwarded")
        || arg.contains("credential-sentinel") || arg == "--dangerously-bypass-approvals-and-sandbox"));
    assert!(!leader.argv.iter().any(|arg| arg.contains("configuration-sentinel")));
    for (key, _) in excluded {
        assert!(!env.contains_key(key), "unrelated {key} reached the tool shell");
    }
    let missing: Vec<_> = dirs
        .into_iter()
        .chain([
            "HOME",
            "TMUX_TMPDIR",
            "TMUX",
            "TMUX_PANE",
            "CODEX_PROXY_ENV",
        ])
        .filter(|&key| {
            !leader
                .env
                .get(key)
                .is_some_and(|value| !value.is_empty() && env.get(key) == Some(value))
        })
        .collect();
    assert!(missing.is_empty(), "Codex native shell lost {missing:?} (external={external})");
    let resolved = Command::new("/bin/sh").env_clear().envs(&env)
        .args(["-c", "command -v team-agent; command -v pi; command -v codex"]).output().unwrap();
    let expected: Vec<_> = ["team-agent", "pi", "codex"].map(|name| rig.stub.join(name)).into();
    let actual: Vec<_> = String::from_utf8(resolved.stdout).unwrap().lines().map(PathBuf::from).collect();
    assert_eq!(actual, expected, "native tool shell must keep the public PATH wrappers first");
    let shell = leader;
    let out = rig.start_fake(&shell, "echo", None);
    assert_eq!(ok(&out, "start from Codex shell")["scope"]["team"], "current");
    ok(&rig.as_leader(&shell, &["stop", "--json"]), "stop from Codex shell");
}

#[test]
fn managed_codex_native_shell_keeps_only_the_authorized_team_context() {
    check_codex_native_shell(false);
}

#[test]
fn external_codex_native_shell_keeps_only_the_authorized_team_context() {
    check_codex_native_shell(true);
}

#[test]
fn r21_worker_spawn_never_inherits_the_leader_pi_session_identity() {
    let rig = Rig::new("r21");
    let l1 = rig.launch("pi", &[]);
    let mut args = vec!["start", "worker"];
    args.extend_from_slice(FAKE);
    args.push("--json");
    // A real Pi tool shell carries the leader's own session identity.
    let out = rig.as_leader_with(&l1, &[("PI_SESSION_FILE", POISON_SESSION_FILE), ("PI_SESSION_ID", POISON_SESSION_ID), ("PI_MODEL", POISON_MODEL)], &args);
    ok(&out, "start from a Pi tool shell");
    let pane = rig.wait_worker_ready(&l1.socket, "current", "worker");
    let overlay: Vec<String> = rig.events().into_iter()
        .filter(|e| e["event"] == "provider.worker.spawn_argv" && e["agent_id"] == "worker")
        .flat_map(|e| e["env_overlay_keys"].as_array().cloned().unwrap_or_default())
        .filter_map(|k| k.as_str().map(str::to_string)).collect();
    for key in ["PI_SESSION_FILE", "PI_SESSION_ID", "PI_MODEL"] {
        assert!(!overlay.contains(&key.to_string()), "M2.10: worker env overlay must not carry the leader's {key}: {overlay:?}");
    }
    for pid in descendants(pane.pid) {
        let env = process_env_text(pid);
        for value in [POISON_SESSION_FILE, POISON_SESSION_ID, POISON_MODEL] {
            assert!(!env.contains(value), "M2.10: worker process {pid} inherited the leader's Pi identity ({value})");
        }
    }
}

// ───────────────────────────── RED: cross-team claim hazard (live run #3 finding) ─────────────────────────────

/// Leader-receiver, claim and leader-registry audit events that name `team`
/// (by `team_id`, `team_key`, `team`, or the registry file path `..__<team>.json`).
fn receiver_events_for(events: &[Value], team: &str) -> Vec<Value> {
    let suffix = format!("__{team}.json");
    events.iter().filter(|e| {
        let name = e["event"].as_str().unwrap_or_default();
        let names_team = ["team_id", "team_key", "team"].iter().any(|k| e[*k].as_str() == Some(team))
            || e["path"].as_str().is_some_and(|p| p.ends_with(&suffix));
        names_team && (name.starts_with("leader_receiver.") || name.starts_with("leader_registry.") || name.contains("claim"))
    }).cloned().collect()
}

fn events_since(rig: &Rig, mark: usize) -> Vec<Value> {
    rig.events().into_iter().skip(mark).collect()
}

fn registry_entries(rig: &Rig, team: &str) -> BTreeMap<String, String> {
    let suffix = format!("__{team}.json");
    fs::read_dir(rig.home.join(".team-agent/leaders")).into_iter().flatten().flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&suffix)))
        .map(|p| (p.display().to_string(), fs::read_to_string(&p).unwrap_or_default()))
        .collect()
}

/// Baseline for the exited peer team, taken only after the peer leader's own launcher has written
/// its legitimate exit receipt (`cleanup_managed_leader_resources` ->
/// `apply_clear_to_leader_receiver`: `leader_receiver.status = "exited"`, pane pointer removed).
/// The registry stops listing the peer as LIVE before that asynchronous write lands, so a snapshot
/// taken right after `leaders` turned could still hold `attached` and later differ for a reason that
/// has nothing to do with the caller. The receipt must land and the peer's team node and registry
/// entry must then stay identical for a full second. Any later change is still attributed to the
/// commands under test.
fn exited_peer_baseline(rig: &Rig, team: &str, peer_pane: &str) -> (Value, BTreeMap<String, String>) {
    let receipt = wait_until("peer leader exit receipt", SETTLE, || {
        let receiver = rig.state()["teams"][team]["leader_receiver"].clone();
        receiver["status"] == json!("exited") && receiver["pane_id"].as_str() != Some(peer_pane)
    });
    assert!(receipt,
        "fixture: the exited peer leader's own launcher must write its exit receipt (leader_receiver.status=exited, \
         pane pointer removed) before the baseline: {}", rig.state()["teams"][team]["leader_receiver"]);
    let sample = || (rig.state()["teams"][team].clone(), registry_entries(rig, team));
    let mut last = sample();
    let mut stable_since = Instant::now();
    let quiet = wait_until("peer team quiescent", SETTLE, || {
        let now = sample();
        if now != last {
            last = now;
            stable_since = Instant::now();
        }
        stable_since.elapsed() >= Duration::from_secs(1)
    });
    assert!(quiet, "fixture: the exited peer team's node and registry entry must settle before the baseline: {:?}", last);
    last
}

/// Live run #3 (c59f5f46): every bare `start`/`stop` from one leader evaluated a leader claim on
/// the PEER team (`leader_receiver.claim_refused reason=previous_owner_alive_refused`, team_id =
/// peer, new_pane_id = caller). It was refused only because the peer leader was alive. Phase B
/// repeats it after the peer leader's provider has exited (GraphEngineering `%100` shape) while
/// its team's worker is still up, where a stray claim would no longer be refused.
#[test]
fn r22_lifecycle_commands_never_claim_or_touch_a_peer_team_whose_leader_exited() {
    let rig = Rig::new("r22");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    ok(&rig.start_fake(&l1, "worker", None), "L1 bare start worker");
    rig.wait_worker_ready(&l1.socket, "current", "worker");

    // Phase 0: L2 (peer of `current`) writes last, so its team becomes the top-level projection.
    let mark = rig.events().len();
    ok(&rig.start_fake(&l2, "w2", None), "L2 bare start w2");
    let w2 = rig.wait_worker_ready(&l2.socket, &t2, "w2");
    let phase0 = receiver_events_for(&events_since(&rig, mark), "current");

    // Phase A: both leaders alive; L1 acts on its own team.
    let mark = rig.events().len();
    let start = ok(&rig.start_fake(&l1, "helper", None), "D7: L1 bare start helper");
    assert_eq!(start["scope"]["team"], json!("current"), "D7: L1's bare start stays on its own team: {start}");
    rig.wait_worker_ready(&l1.socket, "current", "helper");
    let phase_a = receiver_events_for(&events_since(&rig, mark), &t2);

    // Phase B: L2's provider exits while T2's worker stays up; L1 keeps acting on its own team.
    rig.kill_provider(&l2);
    wait_until("L2 observed as exited", SETTLE, || {
        rig.leaders().1.iter().all(|e| e["pane_id"].as_str() != Some(l2.pane.as_str()) || e["status"] != "LIVE")
    });
    assert!(rig.pane_alive(&l2.socket, &w2.id), "M6.3: the exit of L2's provider must not kill its team's worker {}", w2.id);
    let (team_before, registry_before) = exited_peer_baseline(&rig, &t2, &l2.pane);
    let mark = rig.events().len();
    ok(&rig.as_leader(&l1, &["stop", "helper", "--json"]), "D7: L1 bare stop helper");
    let team_stop = ok(&rig.as_leader(&l1, &["stop", "--json"]), "D7: L1 bare team stop");
    assert!(wait_until("L1 team panes gone", SETTLE, || rig.agent_pane(&l1.socket, "current", "worker").is_none()),
        "D7: L1's bare team stop must stop its own team: {team_stop}");
    std::thread::sleep(Duration::from_secs(2));
    let phase_b = receiver_events_for(&events_since(&rig, mark), &t2);

    assert!(phase0.is_empty() && phase_a.is_empty() && phase_b.is_empty(),
        "D7: a leader's bare lifecycle commands must never evaluate, claim, rebind, register or unregister the PEER \
         team's leader receiver (live run #3: `leader_receiver.claim_refused` team_id=<peer> new_pane_id=<caller> on every \
         start/stop):\n  L2 start -> events naming `current`: {phase0:?}\n  L1 start, peer alive -> events naming {t2}: \
         {phase_a:?}\n  L1 stop + team stop, peer exited -> events naming {t2}: {phase_b:?}");
    let team_after = rig.state()["teams"][&t2].clone();
    assert_eq!(team_after["team_owner"], team_before["team_owner"],
        "D7: the exited peer's team_owner must stay unchanged (no cross-team claim)");
    assert_eq!(team_after["leader_receiver"], team_before["leader_receiver"],
        "D7: the exited peer's leader_receiver must stay unchanged");
    assert_eq!(registry_entries(&rig, &t2), registry_before, "D7: the peer team's leader registry entry must stay unchanged");
    assert!(rig.pane_alive(&l2.socket, &w2.id), "D7: L1's lifecycle commands must not touch the peer team's worker {}", w2.id);
    assert_eq!(rig.row(&t2, "w2")["status"], json!("running"), "D7: the peer team's worker row stays running: {}", rig.row(&t2, "w2"));
}

/// Probe p01 on c05c4606 (the r22 fix): once a leader has stopped its own team, its registry
/// entry is gone, so its caller-team lookup returns nothing. A later bare command from the same
/// leader pane then fell back to the top-level (peer) team: it evaluated a claim on it, and its
/// refusal told the caller to run `claim-leader --confirm` against the peer team. Its bare status
/// listed the peer team's roster.
#[test]
fn r23_after_its_own_team_stop_a_leader_never_falls_back_to_the_exited_peer_team() {
    let rig = Rig::new("r23");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    ok(&rig.start_fake(&l1, "worker", None), "L1 bare start worker");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    // L2 writes last, so its team becomes the top-level projection.
    ok(&rig.start_fake(&l2, "w2", None), "L2 bare start w2");
    let w2 = rig.wait_worker_ready(&l2.socket, &t2, "w2");
    ok(&rig.as_leader(&l1, &["stop", "--json"]), "L1 bare team stop");
    assert!(wait_until("L1 team panes gone", SETTLE, || rig.agent_pane(&l1.socket, "current", "worker").is_none()),
        "fixture: L1's bare team stop must stop its own team");
    rig.kill_provider(&l2);
    wait_until("L2 observed as exited", SETTLE, || {
        rig.leaders().1.iter().all(|e| e["pane_id"].as_str() != Some(l2.pane.as_str()) || e["status"] != "LIVE")
    });
    assert!(rig.pane_alive(&l2.socket, &w2.id), "M6.3: the exit of L2's provider must not kill its team's worker {}", w2.id);
    let (team_before, registry_before) = exited_peer_baseline(&rig, &t2, &l2.pane);
    let mark = rig.events().len();
    // Any mention of the peer team key or the peer leader's uuid means the command resolved to the peer team.
    let names_peer = |out: &Out| out.all().contains(&t2) || out.all().contains(&l2.uuid());

    let stop = rig.as_leader(&l1, &["stop", "--json"]);
    assert!(!names_peer(&stop),
        "D7: after its own team stop, L1's bare `stop` must stay on its own team; it must never resolve to the peer team \
         {t2} (p01 on c05c4606: owner gate refusal with the peer's team_owner and `claim-leader --confirm`): {stop:?}");
    let status = rig.as_leader(&l1, &["status", "--json"]);
    let listed = serde_json::from_str::<Value>(status.stdout.trim()).ok()
        .and_then(|v| v["nodes"].as_array().cloned()).unwrap_or_default()
        .iter().filter_map(|n| n["name"].as_str().map(str::to_string)).collect::<BTreeSet<_>>();
    assert!(!listed.contains("w2") && !names_peer(&status),
        "D4/D7: after its own team stop, L1's bare `status` must not list the peer team {t2}'s roster: {status:?}");
    let mut args = vec!["start", "helper"];
    args.extend_from_slice(FAKE);
    args.push("--json");
    let start = rig.as_leader(&l1, &args);
    assert!(!names_peer(&start),
        "D7: after its own team stop, L1's bare `start` must never resolve to the peer team {t2}: {start:?}");
    if !start.refused() {
        assert_eq!(start.json()["scope"]["team"], json!("current"), "D7: L1's bare start stays on its own team: {}", start.stdout);
    }
    std::thread::sleep(Duration::from_secs(2));

    let stray = receiver_events_for(&events_since(&rig, mark), &t2);
    assert!(stray.is_empty(),
        "D7: after its own team stop, L1's bare stop/status/start must never evaluate, claim, rebind, register or \
         unregister the exited peer team {t2}'s leader receiver: {stray:?}");
    let team_after = rig.state()["teams"][&t2].clone();
    assert_eq!(team_after["team_owner"], team_before["team_owner"], "D7: the exited peer's team_owner must stay unchanged");
    assert_eq!(team_after["leader_receiver"], team_before["leader_receiver"], "D7: the exited peer's leader_receiver must stay unchanged");
    assert!(team_after["agents"].get("helper").is_none(), "D7: L1's start must never admit a seat into the peer team: {}", team_after["agents"]);
    assert_eq!(registry_entries(&rig, &t2), registry_before, "D7: the peer team's leader registry entry must stay unchanged");
    assert!(rig.pane_alive(&l2.socket, &w2.id), "D7: L1's commands must not touch the peer team's worker {}", w2.id);
    assert_eq!(rig.row(&t2, "w2")["status"], json!("running"), "D7: the peer team's worker row stays running: {}", rig.row(&t2, "w2"));
}

// ───────────────────────────── RED: concurrent starts from two leaders (live run #4 finding) ─────────────────────────────

/// Live run #4 (c05c4606): L2's bare `start bravo` and L1's bare `start alpha` overlapped. L1's
/// alpha kept its row in `teams.current`, but it was spawned in the PEER's tmux session from the
/// peer's start-source, and `teams.current.session_name` was overwritten with the peer's session.
/// L1's own worker then became unobservable (`stop worker` failed with "unknown physical
/// identity"). Probe p02 reproduced it hermetically: concurrent bare starts left
/// `teams.current.session_name` empty or set to a leader session, spawned workers into that leader
/// session, and some starts failed.
#[test]
fn r24_concurrent_bare_starts_from_two_leaders_stay_in_their_own_team_session_and_start_source() {
    let rig = Rig::new("r24");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    let start_bypass = |leader: &Leader, agent: &str| {
        rig.as_leader(leader, &["start", agent, "--provider", "fake", "--model", "fake", "--bypass", "true", "--json"])
    };
    let mut bad: Vec<String> = Vec::new();
    for round in 0..3 {
        let pair = [(l1.clone(), "current".to_string(), format!("a{round}")), (l2.clone(), t2.clone(), format!("b{round}"))];
        let barrier = std::sync::Barrier::new(2);
        let outs: Vec<Out> = std::thread::scope(|s| {
            let handles: Vec<_> = pair.iter().map(|(leader, _, agent)| {
                let barrier = &barrier;
                let start_bypass = &start_bypass;
                s.spawn(move || {
                    barrier.wait();
                    start_bypass(leader, agent)
                })
            }).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for ((_, team, agent), out) in pair.iter().zip(&outs) {
            let body = serde_json::from_str::<Value>(out.stdout.trim()).unwrap_or(Value::Null);
            if out.code != 0 || body["ok"] != json!(true) || body["scope"]["team"].as_str() != Some(team.as_str()) {
                bad.push(format!("round {round}: {team}/{agent}: concurrent bare start must succeed in its own team: exit={} body={body}", out.code));
            }
        }
        for (leader, team, agent) in &pair {
            let marker = format!("TEAM_AGENT_FAKE_READY agent={agent}");
            let mut pane = None;
            wait_until(&format!("{team}/{agent} ready in its own session"), SETTLE, || {
                pane = rig.agent_pane(&leader.socket, team, agent).filter(|p| rig.pane_text(&leader.socket, &p.id).contains(&marker));
                pane.is_some()
            });
            let elsewhere: Vec<String> = rig.panes(&leader.socket).into_iter()
                .filter(|p| p.window == *agent && !p.session.ends_with(&format!("-{team}"))).map(|p| p.session).collect();
            let row = rig.row(team, agent);
            match &pane {
                None => bad.push(format!("round {round}: {team}/{agent}: no live ready pane in a `-{team}` session; panes elsewhere={elsewhere:?} row={row}")),
                Some(p) if row["pane_id"].as_str() != Some(p.id.as_str()) =>
                    bad.push(format!("round {round}: {team}/{agent}: state row names {} but the live pane is {}", row["pane_id"], p.id)),
                Some(_) => {}
            }
            if !elsewhere.is_empty() {
                bad.push(format!("round {round}: {team}/{agent}: a window was spawned outside its own team session: {elsewhere:?}"));
            }
        }
        let state = rig.state();
        for team in ["current", t2.as_str()] {
            let session = state["teams"][team]["session_name"].as_str().unwrap_or_default();
            if !session.ends_with(&format!("-{team}")) || session.starts_with("team-agent-leader-") {
                bad.push(format!("round {round}: teams.{team}.session_name must stay that team's own worker session, got {session:?}"));
            }
        }
    }
    for e in rig.events() {
        let agent = e["agent_id"].as_str().unwrap_or_default();
        let team = if agent.starts_with('a') && agent.len() == 2 { "current" } else if agent.starts_with('b') && agent.len() == 2 { t2.as_str() } else { continue };
        if e["event"] == "worker.spawn_dangerously_skip_permissions" {
            let path = e["spec_source_path"].as_str().unwrap_or_default();
            if !path.is_empty() && !path.contains(&format!("/start-source/{team}/")) {
                bad.push(format!("{team}/{agent}: bypass spec_source_path names another team's start-source: {path}"));
            }
        }
        if e["event"] == "start_agent.agent_start" {
            if let Some(session) = e["session"].as_str() {
                if !session.ends_with(&format!("-{team}")) {
                    bad.push(format!("{team}/{agent}: start_agent.agent_start session is not the team's own session: {session}"));
                }
            }
        }
    }
    assert!(bad.is_empty(),
        "M1.4/D4: concurrent bare starts from two leaders must each stay in their own team (own tmux session, own \
         start-source, own session_name, state row = live pane); live run #4 on c05c4606 spawned L1's seat in the peer's \
         session and overwrote teams.current.session_name:\n{}", bad.join("\n"));
}

// ───────────────────────────── RED: team stop process-tree scope (live run #4 MS11 finding) ─────────────────────────────

/// Live run #4 MS11 (c05c4606): with `teams.current.session_name` corrupted to the peer team's
/// session (the r24 defect), L1's bare team `stop` spared the peer's tmux session, but its
/// `shutdown.process_tree` step still signalled 5 child processes under the PEER's worker
/// panes (`transport.pre_kill_audit team=current owner_evidence=argv+cwd+state_pid_tree`).
/// Defense in depth: whatever the projection says, a team stop must never target a process
/// that belongs to another team's pane.
#[test]
fn r25_team_stop_never_signals_a_process_of_a_peer_team_pane_even_with_a_corrupted_session_name() {
    let rig = Rig::new("r25");
    let (l1, l2) = rig.dual_pi();
    let t2 = assert_auto_leader_team(&l1, &l2);
    ok(&rig.start_fake(&l1, "worker", None), "L1 bare start worker");
    rig.wait_worker_ready(&l1.socket, "current", "worker");
    ok(&rig.start_fake(&l2, "w2", None), "L2 bare start w2");
    let w2 = rig.wait_worker_ready(&l2.socket, &t2, "w2");
    // Corrupt the projection exactly as live run #4 left it.
    let path = rig.ws.join(".team/runtime/state.json");
    let mut state = rig.state();
    let peer_session = state["teams"][&t2]["session_name"].as_str().unwrap_or_default().to_string();
    assert!(peer_session.ends_with(&format!("-{t2}")), "fixture: peer session recorded: {}", state["teams"][&t2]);
    state["teams"]["current"]["session_name"] = json!(peer_session.clone());
    fs::write(&path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    let peer_tree: BTreeSet<u32> = descendants(w2.pid).into_iter().collect();
    let mark = rig.events().len();

    let stop = rig.as_leader(&l1, &["stop", "--json"]);
    std::thread::sleep(Duration::from_secs(3));

    let peer_ids: BTreeSet<String> = peer_tree.iter().map(u32::to_string)
        .chain([peer_session.clone(), w2.id.clone()]).collect();
    let audits: Vec<Value> = events_since(&rig, mark).into_iter()
        .filter(|e| e["event"] == "transport.pre_kill_audit")
        .filter(|e| e["targets"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|t| peer_ids.contains(t)))
        .collect();
    assert!(audits.is_empty(),
        "D4 defense in depth: L1's team stop must never target a process, pane or session of the peer team {t2} \
         (peer pane {} tree {peer_tree:?}, session {peer_session}) even when teams.current.session_name is corrupted \
         (live run #4: shutdown.process_tree signalled the peer workers' children): {audits:?} stop={stop:?}", w2.id);
    let dead: Vec<u32> = peer_tree.iter().copied()
        .filter(|pid| Command::new("kill").args(["-0", &pid.to_string()]).output().is_ok_and(|o| !o.status.success())).collect();
    assert!(dead.is_empty(), "D4: every process of the peer worker pane {} must survive L1's team stop; gone: {dead:?} stop={stop:?}", w2.id);
    assert!(rig.pane_alive(&l2.socket, &w2.id), "D4: the peer worker pane {} must survive L1's team stop", w2.id);
    assert_eq!(rig.row(&t2, "w2")["status"], json!("running"), "D4: the peer worker row stays running: {}", rig.row(&t2, "w2"));
}

/// M32 lock C6 (displaced): L2 takes L1's team with an explicit `claim-leader --confirm`.
/// L1 still sends with an explicit `--team`; it is never refused for its leader scope.
#[test]
fn m32_b3_a_displaced_leader_still_sends_with_an_explicit_team() {
    let rig = Rig::new("m32b3");
    let (l1, l2) = rig.dual_pi();
    let team = l1.team();
    ok(&rig.start_fake(&l1, "worker", Some(&team)), "fixture: L1 starts a worker");
    ok(&rig.as_leader(&l2, &["claim-leader", "--team", &team, "--confirm", "--json"]), "fixture: L2 takes L1's team with --confirm");
    let sent = rig.as_leader(&l1, &["send", "worker", "m32-b3", "--team", &team, "--mailbox", "--json"]);
    assert_eq!(sent.code, 0, "{sent:?}");
    assert!(!sent.all().contains("leader scope could not be verified"), "{sent:?}");
    assert_eq!(sent.json()["status"], json!("stored"), "{sent:?}");
    assert!(inbox_text(&rig.ws, &team, "worker").contains("m32-b3"), "the worker inbox must hold the message: {sent:?}");
}
