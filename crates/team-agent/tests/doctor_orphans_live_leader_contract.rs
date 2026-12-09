//! Contract: L2 backend:terminal/the-orphan-gate-reports-and-removes-only-orphans-of-its-own-workspace
//! (Issue #496).
//!
//! - A live leader of this workspace owns its own pieces: every process in its
//!   recorded leader pane's process tree (such as its own
//!   `team-agent mcp-server --workspace <ws>`) and the tmux session that holds
//!   that pane are never reported, not even as `unowned`, also after its team
//!   was stopped (the receiver is cleared; the owner record keeps the pane, its
//!   pid and its birth identity).
//! - Once the recorded birth no longer matches, the same pieces are judged like
//!   any other candidate (guard).
//! - A session on the tmux server of another workspace is never a candidate,
//!   whatever the working directory of its panes; an unowned session on this
//!   workspace's own server is still reported (guard).
//!
//! Hermetic: real tmux servers on private sockets under a short private root
//! that the doctor child sees as TMPDIR and TMUX_TMPDIR; stand-in processes are
//! `/bin/bash` and `/bin/sleep`; every child starts from a cleared environment.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

struct Case {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    tmux: PathBuf,
    sockets: Vec<PathBuf>,
}

impl Drop for Case {
    fn drop(&mut self) {
        for socket in &self.sockets {
            let _ = Command::new(&self.tmux).arg("-S").arg(socket).arg("kill-server").output();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn tmux_binary() -> PathBuf {
    std::env::var_os("CONTRACT_TMUX")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("tmux"))
                .find(|path| path.is_file())
        })
        .expect("tmux is required for this contract")
}

fn uid() -> String {
    let out = Command::new("id").arg("-u").output().expect("id -u");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn case(tag: &str) -> Case {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // Short root: tmux socket paths must stay below the AF_UNIX path limit.
    let short = if cfg!(target_os = "macos") { PathBuf::from("/private/tmp") } else { PathBuf::from("/tmp") };
    let root = short.join(format!(
        "olc-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("ws");
    let home = root.join("home");
    for dir in [&ws, &home] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let sockets_dir = root.join(format!("tmux-{}", uid()));
    std::fs::create_dir_all(&sockets_dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sockets_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = root.canonicalize().unwrap();
    let ws = root.join("ws");
    let home = root.join("home");
    Case { root, ws, home, tmux: tmux_binary(), sockets: Vec::new() }
}

impl Case {
    fn socket_dir(&self) -> PathBuf {
        self.root.join(format!("tmux-{}", uid()))
    }

    fn own_socket_name(&self) -> String {
        format!("ta-{}", team_agent::tmux_backend::workspace_short_hash_pub(&self.ws))
    }

    /// Start a detached session on `socket_name` whose only pane runs `argv`
    /// with its working directory in the workspace. Returns (pane_id, pane_pid).
    fn session(&mut self, socket_name: &str, session: &str, argv: &[&str]) -> (String, u32) {
        self.session_with_env(socket_name, session, argv, &[])
    }

    /// Like `session`, with extra environment for the new server and its pane,
    /// so a stand-in title never appears in the tmux server's own argv.
    fn session_with_env(&mut self, socket_name: &str, session: &str, argv: &[&str], env: &[(&str, String)]) -> (String, u32) {
        let socket = self.socket_dir().join(socket_name);
        let out = Command::new(&self.tmux)
            .arg("-S").arg(&socket)
            .args(["new-session", "-d", "-P", "-F", "#{pane_id} #{pane_pid}", "-s", session, "-c"])
            .arg(&self.ws)
            .args(argv)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .envs(env.iter().map(|(key, value)| (*key, value.as_str())))
            .output()
            .expect("start tmux session");
        assert!(out.status.success(), "tmux new-session failed: {}", String::from_utf8_lossy(&out.stderr));
        if !self.sockets.contains(&socket) {
            self.sockets.push(socket);
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (pane, pid) = text.split_once(' ').expect("pane id and pid");
        (pane.to_string(), pid.parse().expect("pane pid"))
    }

    fn socket_path(&self, socket_name: &str) -> String {
        self.socket_dir().join(socket_name).display().to_string()
    }

    fn write_state(&self, state: &Value) {
        let runtime = self.ws.join(".team").join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("state.json"), serde_json::to_vec_pretty(state).unwrap()).unwrap();
    }

    fn doctor(&self) -> (Output, Value) {
        let tool_path = std::env::join_paths(
            std::iter::once(self.tmux.parent().unwrap().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args(["doctor", "--workspace"])
            .arg(&self.ws)
            .args(["--gate", "orphans", "--json"])
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", &self.root)
            .env("TMUX_TMPDIR", &self.root)
            .env("PATH", tool_path)
            .current_dir(&self.ws)
            .output()
            .expect("run team-agent doctor");
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let body = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
            panic!("doctor must answer JSON: {error}; stdout={stdout} stderr={}", String::from_utf8_lossy(&output.stderr))
        });
        (output, body)
    }
}

/// The leader pane stand-in: a bash pane root whose child is a process titled
/// as the leader's own team MCP server for this workspace. The title travels in
/// the environment, so neither the tmux server nor the pane root carries it.
const LEADER_PANE_ARGV: [&str; 3] = ["/bin/bash", "-c", "(exec -a \"$MCP_TITLE\" /bin/sleep 120) & wait"];

fn mcp_title(ws: &Path) -> (&'static str, String) {
    ("MCP_TITLE", format!("team-agent mcp-server --workspace {}", ws.display()))
}

fn mcp_child_of(parent: u32) -> u32 {
    for _ in 0..50 {
        let out = Command::new("ps").args(["-axo", "pid=,ppid=,command="]).output().expect("ps");
        let found = String::from_utf8_lossy(&out.stdout).lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            let pid: u32 = parts.next()?.parse().ok()?;
            let ppid: u32 = parts.next()?.parse().ok()?;
            let command = parts.collect::<Vec<_>>().join(" ");
            (ppid == parent && command.contains("mcp-server")).then_some(pid)
        });
        if let Some(pid) = found {
            return pid;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the MCP stand-in child of pid {parent} did not appear");
}

fn birth(pid: u32) -> String {
    team_agent_contract::host::process::process_birth_identity(pid).expect("readable birth identity")
}

/// A team that a clean stop has just shut down while its managed leader lives
/// on: the receiver is cleared and the owner record keeps the leader pane.
fn stopped_team_state(case: &Case, session: &str, socket_name: &str, pane: &str, pane_pid: u32, birth: &str) -> Value {
    let socket = case.socket_path(socket_name);
    let team = json!({
        "team_key": "teamb",
        "generation": "teamb",
        "status": "shutdown",
        "session_name": session,
        "tmux_socket": socket,
        "workspace": case.ws.display().to_string(),
        "team_dir": case.ws.join(".team").join("teamb").display().to_string(),
        "is_external_leader": false,
        "leader_receiver": null,
        "team_owner": {
            "pane_id": pane,
            "tmux_socket": socket,
            "pane_pid": pane_pid,
            "pane_birth_identity": birth,
            "leader_session_uuid": "0123456789abcdef0123456789abcdef",
            "owner_epoch": 1
        },
        "agents": {
            "g1": {"agent_id": "g1", "status": "stopped", "provider": "claude", "window": "g1"}
        }
    });
    json!({"schema_version": 1, "active_team_key": "teamb", "teams": {"teamb": team}})
}

fn rows(body: &Value) -> Vec<Value> {
    body["orphans"].as_array().cloned().unwrap_or_default()
}

#[test]
fn a_live_leaders_own_mcp_server_and_the_session_holding_its_pane_are_not_orphans_after_its_team_stopped() {
    let mut case = case("own");
    let own = case.own_socket_name();
    let session = format!("team-{}-teamb", own.trim_start_matches("ta-"));
    let title = mcp_title(&case.ws);
    let (pane, pane_pid) = case.session_with_env(&own, &session, &LEADER_PANE_ARGV, &[title]);
    let mcp_pid = mcp_child_of(pane_pid);
    case.write_state(&stopped_team_state(&case, &session, &own, &pane, pane_pid, &birth(pane_pid)));

    let (out, body) = case.doctor();
    let mut violated = Vec::new();
    for row in rows(&body) {
        if row["pid"] == json!(mcp_pid) {
            violated.push(format!("the live leader's own MCP server (pid {mcp_pid}, in its pane's process tree) was listed: {row}"));
        }
        if row["kind"] == "tmux_session" && row["session"] == json!(session) {
            violated.push(format!("the session holding the live leader pane ({session}) was listed: {row}"));
        }
    }
    if body["ok"] != json!(true) || body["status"] != "passed" || out.status.code() != Some(0) {
        violated.push(format!(
            "with nothing else left the gate must answer ok=true, status=passed, exit 0; got ok={} status={} exit={:?}",
            body["ok"], body["status"], out.status.code()
        ));
    }
    assert!(
        violated.is_empty(),
        "orphan gate: a live leader of this workspace owns every process in its recorded leader pane's \
         process tree and the tmux session holding that pane, also after its team stopped; they are \
         never reported, not even as unowned. Violated: {violated:#?}\nbody={body}"
    );
}

#[test]
fn a_leader_record_whose_birth_no_longer_matches_owns_nothing() {
    let mut case = case("stale");
    let own = case.own_socket_name();
    let session = format!("team-{}-teamb", own.trim_start_matches("ta-"));
    let title = mcp_title(&case.ws);
    let (pane, pane_pid) = case.session_with_env(&own, &session, &LEADER_PANE_ARGV, &[title]);
    let mcp_pid = mcp_child_of(pane_pid);
    case.write_state(&stopped_team_state(&case, &session, &own, &pane, pane_pid, "unix:0:0"));

    let (_out, body) = case.doctor();
    let all = rows(&body);
    let mcp = all.iter().find(|row| row["pid"] == json!(mcp_pid));
    let held = all.iter().find(|row| row["kind"] == "tmux_session" && row["session"] == json!(session));
    assert!(
        mcp.is_some_and(|row| row["reason"] == "unowned" && row["action"] == "report")
            && held.is_some_and(|row| row["reason"] == "unowned" && row["action"] == "report"),
        "orphan gate: once the recorded leader birth no longer matches, the MCP process and the session \
         are judged like any other candidate (reported unowned, report-only); mcp={mcp:?} session={held:?}\nbody={body}"
    );
}

#[test]
fn a_session_on_another_workspaces_tmux_server_is_never_an_orphan_candidate() {
    let mut case = case("foreign");
    let own = case.own_socket_name();
    let other = if own == "ta-0123456789ab" { "ta-ba9876543210".to_string() } else { "ta-0123456789ab".to_string() };
    case.session(&other, "another-workspace-shell", &["/bin/sleep", "120"]);
    case.session(&own, "unowned-here", &["/bin/sleep", "120"]);

    let (_out, body) = case.doctor();
    let all = rows(&body);
    let foreign: Vec<&Value> = all.iter().filter(|row| row["tmux_socket"] == json!(other)).collect();
    let here = all.iter().find(|row| row["kind"] == "tmux_session" && row["session"] == "unowned-here");
    assert!(
        foreign.is_empty(),
        "orphan gate: a session on the tmux server of another workspace (socket {other}, not this \
         workspace's {own}) is never a candidate, whatever the working directory of its panes; \
         listed: {foreign:#?}\nbody={body}"
    );
    assert!(
        here.is_some_and(|row| row["reason"] == "unowned" && row["action"] == "report"),
        "orphan gate guard: a session on this workspace's own server that no live team owns is still \
         reported unowned (report-only); got {here:?}\nbody={body}"
    );
}
