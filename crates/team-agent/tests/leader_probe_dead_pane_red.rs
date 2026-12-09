//! RED suite: one dead pane must not make the leader probe unavailable for a whole tmux server
//! (Issue #591).
//!
//! `team-agent leaders` checks every registered leader with one pane probe per tmux server. It reads
//! each pane's id, pid, dead flag, exit status and session. A pane whose process has exited is kept
//! by its server as a dead pane when `remain-on-exit` is on. tmux 3.8 prints `#{pane_pid}` only
//! while the pane's pty is open, so such a pane answers the probe with an empty pid (tmux 3.7c still
//! prints the exited process's pid).
//!
//! Contract:
//! - the dead pane is an exited pane with no pid;
//! - a live leader elsewhere on the same server stays LIVE;
//! - a leader on the dead pane is STALE `leader_pane_dead`.
//!
//! Still a failure of the whole probe (STALE `leader_probe_unavailable`, never a guessed LIVE):
//! - a live pane with an empty or non-numeric pid;
//! - a dead pane with a non-empty non-numeric pid;
//! - any other malformed line;
//! - a failed or empty tmux answer.
//!
//! The `*_frames` cases answer the probe from a `tmux` shim on the CLI's `PATH`, so they do not
//! depend on the installed tmux. The `real_tmux_*` cases use a fixture-owned server of the tmux under
//! test (`CONTRACT_TMUX`, else `tmux` on `PATH`): they are RED with tmux 3.8 and green with tmux 3.7c.
//!
//! `r_*` cases are RED before the fix; `g_*` cases are guards that stay green.
//!
//! Every case drives the real CLI inside a hermetic HOME, and reads only `leaders --json` output.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};

use hermetic_guard::{fixture_tmux_binary, short_tmux_socket, HermeticTestEnv};

static N: AtomicU64 = AtomicU64::new(0);

fn next() -> u64 {
    N.fetch_add(1, Ordering::Relaxed)
}

struct Fx {
    env: HermeticTestEnv,
    tmux: PathBuf,
    stub: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(&format!("ldp-{tag}"));
        let tmux = fixture_tmux_binary();
        let bin = env.root().join("bin");
        std::fs::create_dir_all(&bin).expect("create stub bin");
        // The leader pane runs a provider-named process (`codex` -> /bin/cat).
        let stub = bin.join("codex");
        std::os::unix::fs::symlink("/bin/cat", &stub).expect("provider stub");
        Self { env, tmux, stub }
    }

    fn tmux(&self, socket: &Path, args: &[&str]) -> Output {
        Command::new(&self.tmux)
            .arg("-S")
            .arg(socket)
            .args(["-f", "/dev/null"])
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .expect("run fixture tmux")
    }

    /// A fixture-owned tmux server that keeps exited panes (`remain-on-exit on`).
    fn server(&self, tag: &str) -> PathBuf {
        let socket = short_tmux_socket(&format!("ldp-{tag}"));
        let keep = format!("keep-{}", next());
        let out = self.tmux(&socket, &["new-session", "-d", "-s", &keep, "exec sleep 900"]);
        assert!(out.status.success(), "fixture: start tmux server: {out:?}");
        self.env.register_owned_tmux_socket(&socket);
        let out = self.tmux(&socket, &["set-window-option", "-g", "remain-on-exit", "on"]);
        assert!(out.status.success(), "fixture: remain-on-exit: {out:?}");
        socket
    }

    /// A new session on `socket` whose single pane runs `command`. Only a long-lived pane's pid is
    /// registered for cleanup: an exited pane's pid may be reused by an unrelated process.
    fn pane(&self, socket: &Path, session: &str, command: &str) -> (String, u32) {
        let root = self.env.root().display().to_string();
        let out = self.tmux(
            socket,
            &["new-session", "-d", "-s", session, "-c", &root, "-P", "-F", "#{pane_id} #{pane_pid}", command],
        );
        assert!(out.status.success(), "fixture: new pane: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (pane, pid) = text.split_once(' ').expect("pane id and pid");
        let pid: u32 = pid.parse().expect("pane pid");
        if command == self.stub.display().to_string() {
            self.env.register_owned_pid(pid);
        }
        (pane.to_string(), pid)
    }

    /// Wait until `pane` is listed dead; return the server's own listing of every pane.
    fn wait_dead(&self, socket: &Path, pane: &str) -> String {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let out = self.tmux(socket, &["list-panes", "-a", "-F", "#{pane_id} dead=#{pane_dead} pid=[#{pane_pid}]"]);
            let listing = String::from_utf8_lossy(&out.stdout).to_string();
            if listing.lines().any(|line| line.starts_with(&format!("{pane} dead=1 "))) {
                let version = Command::new(&self.tmux).arg("-V").output().map(|o| o.stdout).unwrap_or_default();
                return format!("{} :: {}", String::from_utf8_lossy(&version).trim(), listing.trim().replace('\n', "; "));
            }
            assert!(Instant::now() < until, "fixture: pane {pane} never died: {listing}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Canonical state for one team whose leader receiver is `receiver`.
    fn seed(&self, ws: &Path, team: &str, receiver: Value) {
        let ws_s = ws.display().to_string();
        let mut state = json!({
            "active_team_key": team, "team_key": team, "status": "alive", "workspace": ws_s,
            "team_dir": ws_s, "transport": {"kind": "tmux"}, "agents": {}, "teams": {}
        });
        state["teams"][team] = json!({
            "team_key": team, "status": "alive", "workspace": ws_s, "team_dir": ws_s, "agents": {},
            "owner_epoch": receiver["owner_epoch"].clone(), "leader_receiver": receiver
        });
        team_agent::state::persist::save_runtime_state(ws, &state).expect("save runtime state");
    }

    /// A schema-v1 discovery entry whose `channel` is a copy of the receiver.
    fn register(&self, ws: &Path, team: &str, channel: Value) {
        let dir = self.env.home().join(".team-agent/leaders");
        std::fs::create_dir_all(&dir).expect("registry dir");
        let ws_s = ws.display().to_string();
        let hash = hash12(&ws_s);
        let short = ws.file_name().and_then(|n| n.to_str()).unwrap_or("workspace").to_string();
        let entry = json!({
            "schema_version": 1, "delivery_name": team, "qualified_name": format!("{short}/{team}"),
            "stable_qualified_name": format!("{hash}/{team}"), "aliases": [], "workspace": ws_s,
            "workspace_hash": hash, "workspace_short": short, "team_key": team, "transport_kind": "direct_tmux",
            "channel": channel, "owner_epoch": 1, "attached_at": "2026-12-09T00:00:00Z",
            "updated_at": "2026-12-09T00:00:00Z", "source": "claim-leader", "status": "attached"
        });
        std::fs::write(dir.join(format!("{hash}__{team}.json")), serde_json::to_string_pretty(&entry).unwrap())
            .expect("write registry entry");
    }

    /// A registered, attached leader on `socket`, pane `pane`, with the recorded session and pid.
    fn leader(&self, tag: &str, team: &str, socket: &Path, pane: &str, session: &str, pid: u32) -> PathBuf {
        let ws = self.env.workspace(tag);
        let receiver = json!({
            "mode": "direct_tmux", "status": "attached", "provider": "codex", "pane_id": pane,
            "session_name": session, "pane_pid": pid, "leader_session_uuid": uuid_for(session),
            "owner_epoch": 1, "attached_at": "2026-12-09T00:00:00Z", "discovery": "claim_leader",
            "tmux_socket": socket.display().to_string()
        });
        self.seed(&ws, team, receiver.clone());
        self.register(&ws, team, receiver);
        ws
    }

    /// `leaders --all --json`, with `path_prefix` (if any) first on the CLI's `PATH`.
    fn leaders(&self, cwd: &Path, path_prefix: Option<&Path>) -> Value {
        let path = format!(
            "{}:{}",
            path_prefix.map_or_else(|| self.tmux.parent().unwrap().to_path_buf(), Path::to_path_buf).display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = self.env.run_cli_env(cwd, &["leaders", "--all", "--json"], &[("PATH", path.as_str())]);
        assert!(out.status.success(), "`leaders --all --json` must exit 0:\n{}", text(&out));
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("`leaders --all --json` stdout must be JSON ({e}):\n{}", text(&out)))
    }

    /// A `tmux` shim that answers the leader probe (`list-panes`) with `frames`, and logs every call.
    /// `frames: None` makes the probe fail (exit 1). Any other tmux subcommand fails.
    fn shim(&self, tag: &str, frames: Option<&str>) -> (PathBuf, PathBuf) {
        let dir = self.env.root().join(format!("shim-{tag}-{}", next()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("calls.log");
        let answer = dir.join("frames.txt");
        let probe = match frames {
            Some(frames) => {
                std::fs::write(&answer, frames).unwrap();
                format!("cat '{}'; exit 0", answer.display())
            }
            None => "echo 'error connecting to server' >&2; exit 1".to_string(),
        };
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \" $* \" in *\" list-panes \"*) {probe};; esac\nexit 1\n",
            log = log.display()
        );
        let shim = dir.join("tmux");
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, log)
    }

    /// A socket path that exists (the probe runs only for an existing socket file); no server behind it.
    fn fake_socket(&self, tag: &str) -> PathBuf {
        let path = self.env.root().join(format!("fake-{tag}-{}.sock", next()));
        std::fs::write(&path, b"").unwrap();
        path
    }
}

fn hash12(s: &str) -> String {
    Sha256::digest(s.as_bytes())[..6].iter().map(|b| format!("{b:02x}")).collect()
}

fn uuid_for(seed: &str) -> String {
    Sha256::digest(seed.as_bytes())[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn text(out: &Output) -> String {
    format!(
        "exit={:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// (status, stale_reason) of the row for `ws`/`team`.
fn row(v: &Value, ws: &Path, team: &str) -> (Option<String>, Option<String>) {
    let ws = ws.display().to_string();
    let row = v["leaders"].as_array().into_iter().flatten()
        .find(|r| r["workspace"].as_str() == Some(ws.as_str()) && r["team_key"].as_str() == Some(team));
    (
        row.and_then(|r| r["status"].as_str()).map(str::to_string),
        row.and_then(|r| r["stale_reason"].as_str()).map(str::to_string),
    )
}

fn live() -> (Option<String>, Option<String>) {
    (Some("LIVE".into()), None)
}

fn stale(reason: &str) -> (Option<String>, Option<String>) {
    (Some("STALE".into()), Some(reason.into()))
}

const SESSION: &str = "team-agent-leader-codex-frames";
const PID: u32 = 48213;

/// One probe line: `#{pane_id}\t#{pane_pid}\t#{pane_dead}\t<exit status option>\t#{session_name}`.
fn line(pane: &str, pid: &str, dead: &str, status: &str, session: &str) -> String {
    format!("{pane}\t{pid}\t{dead}\t{status}\t{session}\n")
}

/// The live leader's own line, matching what its receiver recorded.
fn leader_line() -> String {
    line("%1", &PID.to_string(), "0", "", SESSION)
}

/// Run `leaders --all --json` for one registered leader on pane `%1`, the probe answered by `frames`.
fn classify(tag: &str, frames: Option<&str>) -> ((Option<String>, Option<String>), String) {
    let fx = Fx::new(tag);
    let socket = fx.fake_socket(tag);
    let ws = fx.leader(tag, tag, &socket, "%1", SESSION, PID);
    let (shim, log) = fx.shim(tag, frames);
    let v = fx.leaders(&ws, Some(&shim));
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    (row(&v, &ws, tag), format!("frames={frames:?}; tmux calls={calls:?}; leaders={v}"))
}

// ---- probe frames ------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_tmux38_dead_sibling_pane_without_pid_keeps_a_live_leader_live_frames() {
    // A sibling pane on the same server exited and is kept: tmux 3.8 prints its pid as empty.
    // The provider exit-status option is unset (as for any pane) or set by Team Agent.
    for status in ["", "0"] {
    let frames = format!("{}{}", leader_line(), line("%7", "", "1", status, "team-crew"));
    let (got, evidence) = classify("r-sibling", Some(&frames));
    assert_eq!(
        got,
        live(),
        "a dead pane whose #{{pane_pid}} is empty (tmux >= 3.8) is an exited pane with no pid; it never makes the \
         server's leader probe unavailable, so the live leader on %1 stays LIVE; {evidence}"
    );
    }
}

#[test]
#[serial(env)]
fn r_tmux38_leader_on_a_dead_pane_without_pid_is_leader_pane_dead_frames() {
    let frames = format!("{}{}", line("%1", "", "1", "", SESSION), line("%7", "512", "0", "", "team-crew"));
    let (got, evidence) = classify("r-own", Some(&frames));
    assert_eq!(
        got,
        stale("leader_pane_dead"),
        "a leader whose own pane is dead with an empty #{{pane_pid}} (tmux >= 3.8) is leader_pane_dead, as with \
         tmux 3.7c, not leader_probe_unavailable; {evidence}"
    );
}

#[test]
#[serial(env)]
fn g_tmux37_dead_sibling_pane_with_pid_keeps_a_live_leader_live_frames() {
    let frames = format!("{}{}", leader_line(), line("%7", "6021", "1", "0", "team-crew"));
    let (got, evidence) = classify("g-37", Some(&frames));
    assert_eq!(got, live(), "positive control (tmux 3.7c dead pane keeps its pid); {evidence}");
    let frames = format!("{}{}", line("%1", &PID.to_string(), "1", "0", SESSION), line("%7", "512", "0", "", "team-crew"));
    let (got, evidence) = classify("g-37-own", Some(&frames));
    assert_eq!(got, stale("leader_pane_dead"), "tmux 3.7c dead leader pane; {evidence}");
}

#[test]
#[serial(env)]
fn g_live_pane_without_pid_makes_the_whole_probe_unavailable_frames() {
    for (label, frames) in [
        ("live sibling, empty pid", format!("{}{}", leader_line(), line("%7", "", "0", "", "team-crew"))),
        ("live sibling, non-numeric pid", format!("{}{}", leader_line(), line("%7", "abc", "0", "", "team-crew"))),
        ("the leader's own live pane, empty pid", format!("{}{}", line("%1", "", "0", "", SESSION), line("%7", "512", "0", "", "team-crew"))),
    ] {
        let (got, evidence) = classify("g-live", Some(&frames));
        assert_eq!(got, stale("leader_probe_unavailable"), "{label}: never a guessed LIVE; {evidence}");
    }
}

#[test]
#[serial(env)]
fn g_dead_pane_with_an_invalid_pid_or_a_malformed_line_makes_the_whole_probe_unavailable_frames() {
    for (label, sibling) in [
        ("dead pane, non-numeric pid", line("%7", "abc", "1", "0", "team-crew")),
        ("dead pane, blank pid", line("%7", " ", "1", "0", "team-crew")),
        ("dead flag neither 0 nor 1, empty pid", line("%7", "", "2", "0", "team-crew")),
        ("dead flag empty, empty pid", line("%7", "", "", "0", "team-crew")),
        ("malformed exit status", line("%7", "", "1", "x", "team-crew")),
        ("missing fields", "%7\t\t1\n".to_string()),
    ] {
        let frames = format!("{}{sibling}", leader_line());
        let (got, evidence) = classify("g-malformed", Some(&frames));
        assert_eq!(got, stale("leader_probe_unavailable"), "{label}: never a guessed LIVE; {evidence}");
    }
}

#[test]
#[serial(env)]
fn g_failed_or_empty_tmux_probe_is_unavailable_frames() {
    let (got, evidence) = classify("g-failed", None);
    assert_eq!(got, stale("leader_probe_unavailable"), "a failed tmux probe; {evidence}");
    let (got, evidence) = classify("g-empty", Some(""));
    assert_eq!(got, stale("leader_probe_unavailable"), "an empty tmux answer; {evidence}");
}

// ---- real tmux ---------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_real_tmux_dead_sibling_pane_keeps_a_live_leader_live() {
    let fx = Fx::new("rt-sibling");
    let socket = fx.server("rt-sibling");
    let session = format!("team-agent-leader-codex-rt-{}", next());
    let (pane, pid) = fx.pane(&socket, &session, &fx.stub.display().to_string());
    let ws = fx.leader("rt-sibling", "rt-sibling", &socket, &pane, &session, pid);
    // A sibling window on the same server whose process exits; the server keeps its dead pane.
    let (sibling, _) = fx.pane(&socket, &format!("crew-{}", next()), "sleep 0.2; exit 0");
    let listing = fx.wait_dead(&socket, &sibling);
    let v = fx.leaders(&ws, None);
    assert_eq!(
        row(&v, &ws, "rt-sibling"),
        live(),
        "a live leader stays LIVE while another pane on its tmux server has exited and is kept (tmux >= 3.8 \
         prints no pid for it); panes: {listing}; leaders={v}"
    );
}

#[test]
#[serial(env)]
fn r_real_tmux_leader_whose_pane_exited_is_leader_pane_dead() {
    let fx = Fx::new("rt-own");
    let socket = fx.server("rt-own");
    let session = format!("team-agent-leader-codex-rt-{}", next());
    let (pane, pid) = fx.pane(&socket, &session, "sleep 0.2; exit 0");
    let ws = fx.leader("rt-own", "rt-own", &socket, &pane, &session, pid);
    let listing = fx.wait_dead(&socket, &pane);
    let v = fx.leaders(&ws, None);
    assert_eq!(
        row(&v, &ws, "rt-own"),
        stale("leader_pane_dead"),
        "a leader whose own pane exited and is kept is leader_pane_dead on every tmux version, never \
         leader_probe_unavailable; panes: {listing}; leaders={v}"
    );
}
