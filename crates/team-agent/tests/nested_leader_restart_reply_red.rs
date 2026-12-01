//! A nested leader restarts its stopped sub-team and keeps hearing its teammates: frozen RED
//! suite (stage1-test-opus).
//!
//! Field incident (GraphEngineering workspace, 2026-11-30T17:23Z .. 2026-12-01T01:48Z, runtime
//! 0.6.2 sha256 5fee6813.. = origin/main f3900f00e).
//! - Topology: root leader (pane %0, team `current`) -> seat `reconstruct-leader-gemini` (pane
//!   %239) -> team `reconstruct-lead` (depth 2) holding the Pi seat `stereo-reconstruct-leader`
//!   (pane %247, the user's nested Android leader). That seat created two depth-3
//!   sub-teams, `corral-recon-android` (seat `android-builder`) and `corral-recon-server` (seat
//!   `server-builder`), both Claude.
//! - 17:23Z quick-start: both sub-teams record `team_owner` = `leader_receiver` = %247. Nine
//!   worker replies to `leader` are delivered live (`submission: physical`, `pane_id: %247`).
//! - 18:54Z the seat runs `team-agent stop --team <sub-team>`. The clean shutdown sets
//!   `leader_receiver = null` and keeps `team_owner.pane_id = %247`.
//! - 01:25Z the seat runs `team-agent start android-builder --workspace . --team
//!   corral-recon-android` (then the same for `server-builder`). The restart's leader auto-attach
//!   calls the generic `claim_leader(confirm = false)`. `bound_pane` falls back to the owner %247,
//!   which is the caller itself, but the cleared receiver has no socket, so the "already bound"
//!   branch is skipped and the owner-liveness probe finds %247 alive. Event
//!   `leader_receiver.claim_refused reason=previous_owner_alive_refused old_pane_id=%247
//!   new_pane_id=%247`. The CLI prints the raw line `team_agent::restart auto_attach_leader failed
//!   reason=force_confirm_required error=leader attach refused: Some(ForceConfirmRequired)` and
//!   still reports `start <team>: completed 1/1`, `Leader: binding pending`.
//! - doctor L6 FAIL (`leader unreachable: leader has no tmux pane`) recommends `team-agent
//!   claim-leader --team <sub-team> --confirm`. That is refused `caller_not_leader_shaped`
//!   ("pane %247 is registered as worker stereo-reconstruct-leader"): the E51 worker-pane guard
//!   scans every team, so the seat's membership of its PARENT team blocks it from re-binding the
//!   sub-team it owns. No legal recovery path exists.
//! - Every later worker reply returns `ok:true status:stored live:false
//!   submission:not_attempted delivery_error:"leader has no tmux pane"` (four replies). The user
//!   saw: "the leader has friction starting the teammates and does not receive their replies".
//!
//!   R1 incident replica: the nested leader restarts its stopped sub-team member with the field
//!      argv. The start is clean (no raw debug line, no pending binding), the sub-team's receiver
//!      is the nested leader's pane again, no self-collision refusal is logged, doctor L6 passes.
//!   R2 a worker reply after that restart reaches the nested leader live and shows in its pane,
//!      exactly like a reply before any stop (G3).
//!   R3 the recovery path doctor recommends works: the recorded owner of a stopped sub-team runs
//!      `claim-leader --team <sub-team> --confirm` and is not refused because it is a worker of
//!      ANOTHER (parent) team.
//!   R4 the recorded owner of a stopped sub-team runs `claim-leader --team <sub-team>` without
//!      `--confirm` and is not refused as "previous owner alive": it is the previous owner.
//!   R5 the same self-collision without nesting: a root leader whose pane shares the workspace
//!      tmux server (like the field's %0) restarts its stopped member and is re-bound without
//!      `--confirm`. It keeps the R1 fix general.
//!   G1 GUARD (green on base): a member seat can neither claim the team it is a worker of nor an
//!      ancestor team, even with `--confirm`; no receiver or owner moves.
//!   G2 GUARD (green on base): a different live pane cannot take the nested team's receiver
//!      without `--confirm`; no receiver or owner moves.
//!   G3 GUARD (green on base, field 17:32Z): before any stop, a worker reply reaches the nested
//!      leader live and shows in its pane. It proves the fixture's delivery path that R2 uses.
//!
//! Fixture: the frozen nesting fixture (hermetic TMUX_TMPDIR/HOME under /private/tmp, stdin-
//! lifeline reaper, bounded CLI calls, one fixture pane as the root leader, `claude` seats from a
//! long-lived PATH stub that records its own environment). "Seat X runs a command" replays the
//! binary under exactly X's recorded environment with `--workspace .`; "worker X replies" drives
//! X's own per-seat MCP config (`team-agent mcp-server`) over stdio with X's recorded environment,
//! which is how the field workers replied.
#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MODEL: &str = "claude-haiku-5-5";
/// Field receipt fragments of the failed restart and of the dead-end recovery.
const RESTART_FRICTION: &[&str] = &["auto_attach_leader failed", "ForceConfirmRequired", "Some(", "binding pending", "team_agent::restart"];
const SELF_REFUSAL_EVENTS: &[&str] = &["leader_receiver.claim_refused", "leader_receiver.rebind_required"];

// ───────────────────────────── fixture ─────────────────────────────

fn scratch_root(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = if Path::new("/private/tmp").is_dir() { "/private/tmp" } else { "/tmp" };
    let root = PathBuf::from(base).join(format!(
        "ta-tnr-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["home", "tt", "envdump", "stub"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    root.canonicalize().unwrap()
}

fn text(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

fn run_bounded(mut command: Command, label: &str, limit: Duration) -> Output {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let child = command.spawn().unwrap();
    let pgid = child.id();
    let (tx, rx) = mpsc::channel();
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

/// Own-group reaper on a stdin lifeline (same machinery as the frozen stop/nesting suites).
const REAPER: &str = r#"trap '' INT HUP TERM; cat >/dev/null
M="--workspace $1"; export M
for pass in 1 2 3; do
  for p in $(/bin/ps -axww -o pid=,command= | /usr/bin/awk 'index($0 " ", ENVIRON["M"] " ") {print $1}'); do kill -KILL "$p" 2>/dev/null; done
  for s in "$1"/tt/tmux-*/* "$1"/c.sock; do [ -S "$s" ] && "$2" -S "$s" kill-server >/dev/null 2>&1; done
  sleep 0.3
done
[ -n "$3" ] || rm -rf "$1""#;

/// A long-lived `claude` stand-in. On start it records its own environment (NUL-separated,
/// written atomically) under `<root>/envdump/<agent id>.env`, then becomes `sleep` with argv0
/// `claude`.
fn stub_claude(dump_dir: &Path) -> String {
    format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.322 (Claude Code)'; exit 0; fi
id="${{TEAM_AGENT_AGENT_ID:-${{TEAM_AGENT_ID:-unknown}}}}"
/usr/bin/perl -e 'open(my $f, ">", $ARGV[0]) or exit 0; for my $k (sort keys %ENV) {{ print $f "$k=$ENV{{$k}}\0" }} close $f; rename $ARGV[0], $ARGV[1]' "{dump}/$id.env.tmp.$$" "{dump}/$id.env"
exec /usr/bin/perl -e 'exec {{"/bin/sleep"}} "claude", "600"'
"#,
        dump = dump_dir.display()
    )
}

struct Fixture {
    reaper: Option<Child>,
    _serial: std::sync::MutexGuard<'static, ()>,
    root: PathBuf,
    home: PathBuf,
    tmux_tmpdir: PathBuf,
    tag: String,
    tmux: PathBuf,
    caller_socket: PathBuf,
    caller_pane: String,
    path_env: String,
}

/// One CLI result: exit code, parsed JSON (Null when stdout is not JSON) and the full text.
struct Res {
    code: Option<i32>,
    json: Value,
    body: String,
}

impl Res {
    fn ok(&self) -> bool {
        self.code == Some(0) && self.json["ok"] == true
    }
}

impl Fixture {
    fn new(label: &str) -> Self {
        let serial = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = scratch_root(label);
        let home = root.join("home");
        let tmux_tmpdir = root.join("tt");
        let tag: String = label.chars().filter(char::is_ascii_alphanumeric).take(6).collect();
        let stub = root.join("stub");
        for provider in ["pi", "codex"] {
            std::fs::write(
                stub.join(provider),
                format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 0.70.0; exit 0; fi\necho \"tnr stub {provider} must not launch: $*\" >&2\nexit 3\n"),
            )
            .unwrap();
        }
        std::fs::write(stub.join("claude"), stub_claude(&root.join("envdump"))).unwrap();
        for provider in ["pi", "codex", "claude"] {
            std::fs::set_permissions(stub.join(provider), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let tmux = tmux_binary();
        let keep = if std::env::var_os("TEAM_AGENT_KEEP_TEST_TMP").is_some() { "keep" } else { "" };
        let reaper = Command::new("/bin/sh")
            .arg("-c")
            .arg(REAPER)
            .arg("tnr-reaper")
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
            .args(["-f", "/dev/null", "new-session", "-d", "-s", "fixture-root-leader", "-c"])
            .arg(&home)
            .args(["-P", "-F", "#{pane_id}", "exec sleep 600"])
            .env("HOME", &home)
            .env("TMUX_TMPDIR", &tmux_tmpdir)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .unwrap();
        assert!(created.status.success(), "fixture caller failed: {}", text(&created));
        let caller_pane = String::from_utf8(created.stdout).unwrap().trim().to_string();
        let path_env = format!("{}:{}:/usr/bin:/bin", stub.display(), tmux.parent().unwrap().display());
        Self { reaper: Some(reaper), _serial: serial, root, home, tmux_tmpdir, tag, tmux, caller_socket, caller_pane, path_env }
    }

    /// Team key for chain level `k` (T1 = the root leader's team, T2 = the nested leader's
    /// parent team, like `reconstruct-lead`).
    fn team(&self, k: usize) -> String {
        format!("tnr{}l{k}", self.tag)
    }

    /// The nested leader's own sub-team (like `corral-recon-android`), depth 3.
    fn sub(&self) -> String {
        format!("tnr{}sub", self.tag)
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_team-agent")
    }

    /// The root leader: the fixture caller pane, identified by the caller tuple every seat
    /// inherits.
    fn as_root(&self, args: &[&str]) -> Command {
        let mut command = Command::new(Self::bin());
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
            .env("TEAM_AGENT_CALLER_PROVIDER", "claude")
            .env("TEAM_AGENT_CALLER_PANE_ID", &self.caller_pane)
            .env("TEAM_AGENT_CALLER_TMUX_ENDPOINT", &self.caller_socket);
        command
    }

    fn dump_path(&self, seat: &str) -> PathBuf {
        self.root.join("envdump").join(format!("{seat}.env"))
    }

    /// The environment the seat's own provider process received, exactly as recorded.
    fn seat_env(&self, seat: &str) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let path = self.dump_path(seat);
        while !path.exists() {
            assert!(Instant::now() < deadline, "seat {seat} never started its provider process (no {})", path.display());
            std::thread::sleep(Duration::from_millis(100));
        }
        let raw = std::fs::read(&path).unwrap();
        let env: BTreeMap<String, String> = raw
            .split(|b| *b == 0)
            .filter(|chunk| !chunk.is_empty())
            .filter_map(|chunk| {
                let entry = String::from_utf8_lossy(chunk).to_string();
                let (key, value) = entry.split_once('=')?;
                Some((key.to_string(), value.to_string()))
            })
            .collect();
        // Hermeticity: replaying must never reach the real HOME or the real tmux tmpdir.
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(self.home.to_str().unwrap()),
            "fixture precondition: seat {seat} must inherit the hermetic HOME; env={env:?}"
        );
        env
    }

    /// The seat runs the binary from its own terminal (its provider's environment, cwd = the
    /// workspace, `--workspace .`), as the incident seat did.
    fn as_seat(&self, seat: &str, args: &[&str]) -> Command {
        let env = self.seat_env(seat);
        let mut command = Command::new(Self::bin());
        command.args(args).args(["--workspace", "."]).current_dir(&self.root).env_clear().envs(env);
        command
    }

    fn run(&self, command: Command, label: &str) -> Res {
        let output = run_bounded(command, label, Duration::from_secs(120));
        let body = text(&output);
        assert!(
            output.status.code().is_some() && output.status.code() != Some(101) && !body.contains("panicked at"),
            "{label}: CLI crashed ({:?}): {body}",
            output.status.code()
        );
        let json = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        Res { code: output.status.code(), json, body }
    }

    fn root_run(&self, args: &[&str]) -> Res {
        self.run(self.as_root(args), &format!("root leader {args:?}"))
    }

    fn seat_run(&self, seat: &str, args: &[&str]) -> Res {
        self.run(self.as_seat(seat, args), &format!("seat {seat} {args:?}"))
    }

    fn state(&self) -> Value {
        let path = self.root.join(".team/runtime/state.json");
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
    }

    fn team_node(&self, team: &str) -> Value {
        self.state().pointer(&format!("/teams/{team}")).cloned().unwrap_or(Value::Null)
    }

    fn row(&self, team: &str, seat: &str) -> Value {
        self.state().pointer(&format!("/teams/{team}/agents/{seat}")).cloned().unwrap_or(Value::Null)
    }

    fn owner_pane(&self, team: &str) -> Option<String> {
        self.team_node(team).pointer("/team_owner/pane_id").and_then(Value::as_str).map(str::to_string)
    }

    fn receiver_pane(&self, team: &str) -> Option<String> {
        self.team_node(team).pointer("/leader_receiver/pane_id").and_then(Value::as_str).map(str::to_string)
    }

    fn binding(&self, team: &str) -> (Option<String>, Option<String>) {
        (self.owner_pane(team), self.receiver_pane(team))
    }

    fn seat_pane(&self, team: &str, seat: &str) -> String {
        self.row(team, seat)["pane_id"].as_str().unwrap_or_else(|| panic!("{team}/{seat} has no pane_id: {}", self.row(team, seat))).to_string()
    }

    /// Every tmux socket under the hermetic TMUX_TMPDIR plus the caller socket.
    fn sockets(&self) -> Vec<PathBuf> {
        let mut out = vec![self.caller_socket.clone()];
        for dir in std::fs::read_dir(&self.tmux_tmpdir).into_iter().flatten().flatten() {
            for entry in std::fs::read_dir(dir.path()).into_iter().flatten().flatten() {
                out.push(entry.path());
            }
        }
        out
    }

    /// Live `pane_id` values on every hermetic tmux server.
    fn live_panes(&self) -> Vec<String> {
        let mut panes = Vec::new();
        for socket in self.sockets() {
            if let Ok(output) = Command::new(&self.tmux).arg("-S").arg(&socket).args(["list-panes", "-a", "-F", "#{pane_id}"]).output() {
                if output.status.success() {
                    panes.extend(String::from_utf8_lossy(&output.stdout).lines().map(str::to_string));
                }
            }
        }
        panes.sort();
        panes
    }

    fn pane_alive(&self, pane: &str) -> bool {
        self.live_panes().iter().any(|p| p == pane)
    }

    /// The visible text of `pane` on whichever hermetic server hosts it.
    fn capture(&self, pane: &str) -> String {
        let mut out = String::new();
        for socket in self.sockets() {
            if let Ok(output) = Command::new(&self.tmux).arg("-S").arg(&socket).args(["capture-pane", "-p", "-J", "-S", "-200", "-t", pane]).output() {
                if output.status.success() {
                    out.push_str(&String::from_utf8_lossy(&output.stdout));
                }
            }
        }
        out
    }

    /// Wait until `team/seat` is a running row with a live pane and its provider has started.
    fn wait_seat(&self, team: &str, seat: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let row = self.row(team, seat);
            let pane = row["pane_id"].as_str().map(str::to_string);
            if row["status"] == "running" && pane.as_deref().is_some_and(|p| self.pane_alive(p)) && self.dump_path(seat).exists() {
                return;
            }
            assert!(Instant::now() < deadline, "{team}/{seat} never became a running seat with a live pane: row={row}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// `start SEAT --team TEAM --provider claude --model ... --bypass true --json`.
    fn start_args<'a>(seat: &'a str, team: &'a str) -> Vec<&'a str> {
        vec!["start", seat, "--team", team, "--provider", "claude", "--model", MODEL, "--bypass", "true", "--json"]
    }

    /// T1 (root leader -> n1) and T2 (n1 -> n2). n2 is the field's `stereo-reconstruct-leader`:
    /// a worker seat of its parent team T2. Both levels are fixture preconditions.
    fn chain2(&self) {
        let t1 = self.team(1);
        let res = self.root_run(&Self::start_args("n1", &t1));
        assert!(res.ok(), "fixture: root leader must start n1 in {t1}: {}", res.body);
        self.wait_seat(&t1, "n1");
        let t2 = self.team(2);
        let res = self.seat_run("n1", &Self::start_args("n2", &t2));
        assert!(res.ok(), "fixture: n1 must start n2 in {t2}: {}", res.body);
        self.wait_seat(&t2, "n2");
    }

    /// The field's 17:23Z state: nested leader n2 quick-starts `builder` in its own new sub-team
    /// (depth 3). Precondition (green on base): the sub-team is owned by and bound to n2's pane.
    /// Returns n2's pane.
    fn nested_leader_with_builder(&self) -> String {
        self.chain2();
        let sub = self.sub();
        let res = self.seat_run("n2", &Self::start_args("builder", &sub));
        assert!(res.ok(), "fixture: nested leader n2 must quick-start builder in its new sub-team {sub}: {}", res.body);
        self.wait_seat(&sub, "builder");
        let n2 = self.seat_pane(&self.team(2), "n2");
        assert_eq!(
            self.binding(&sub),
            (Some(n2.clone()), Some(n2.clone())),
            "fixture precondition (field 17:23Z): {sub} is owned by and bound to its creator n2 {n2}: {}",
            self.team_node(&sub)
        );
        n2
    }

    /// The field's 18:54Z step: n2 stops its whole sub-team. Precondition: the stop succeeds and
    /// the member is stopped.
    fn stop_sub(&self) {
        let sub = self.sub();
        let res = self.seat_run("n2", &["stop", "--team", &sub, "--json"]);
        assert!(res.ok(), "fixture: n2 owns {sub} and must stop it: {}", res.body);
        assert_eq!(self.row(&sub, "builder")["status"], "stopped", "fixture: builder is stopped after the team stop: {}", self.row(&sub, "builder"));
    }

    /// The field's 01:25Z step, with the field argv (human output, no provider flags):
    /// `team-agent start builder --workspace . --team <sub>` from n2's own terminal.
    fn restart_builder(&self) -> Res {
        let sub = self.sub();
        let _ = std::fs::remove_file(self.dump_path("builder"));
        let res = self.seat_run("n2", &["start", "builder", "--team", &sub]);
        if res.code == Some(0) {
            self.wait_seat(&sub, "builder");
        }
        res
    }

    /// A root leader whose own pane lives on the WORKSPACE tmux server, like the field root
    /// leader %0 (session `team-agent-leader-pi-*` on the workspace socket). The workspace server
    /// exists once T1 is started (fixture precondition). Returns (workspace socket, leader pane).
    fn colocated_root_leader(&self) -> (String, String) {
        let t1 = self.team(1);
        let res = self.root_run(&Self::start_args("n1", &t1));
        assert!(res.ok(), "fixture: root leader must start n1 in {t1}: {}", res.body);
        self.wait_seat(&t1, "n1");
        let socket = self.team_node(&t1)["tmux_socket"].as_str().unwrap_or_else(|| panic!("fixture: {t1} records no tmux_socket: {}", self.team_node(&t1))).to_string();
        let out = Command::new(&self.tmux)
            .arg("-S")
            .arg(&socket)
            .args(["new-session", "-d", "-s", "fixture-colocated-leader", "-P", "-F", "#{pane_id}"])
            .arg(self.root.join("stub/claude"))
            .env("HOME", &self.home)
            .env("TMUX_TMPDIR", &self.tmux_tmpdir)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture: colocated leader pane failed: {}", text(&out));
        (socket, String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// The colocated root leader runs the binary from its own pane.
    fn colocated_run(&self, socket: &str, pane: &str, args: &[&str]) -> Res {
        let mut command = Command::new(Self::bin());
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
            .env("TMUX", format!("{socket},0,0"))
            .env("TMUX_PANE", pane)
            .env("TEAM_AGENT_CALLER_PROVIDER", "claude")
            .env("TEAM_AGENT_CALLER_PANE_ID", pane)
            .env("TEAM_AGENT_CALLER_TMUX_ENDPOINT", socket);
        self.run(command, &format!("colocated root leader {args:?}"))
    }

    fn events_path(&self) -> PathBuf {
        self.root.join(".team/logs/events.jsonl")
    }

    fn events_offset(&self) -> u64 {
        std::fs::metadata(self.events_path()).map(|m| m.len()).unwrap_or(0)
    }

    fn events_since(&self, offset: u64) -> Vec<Value> {
        let raw = std::fs::read(self.events_path()).unwrap_or_default();
        let tail = raw.get(offset as usize..).unwrap_or_default();
        String::from_utf8_lossy(tail).lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    /// Lease refusals logged for `team` since `offset` (the field logged both kinds for %247).
    fn refusals_since(&self, offset: u64, team: &str) -> Vec<Value> {
        self.events_since(offset)
            .into_iter()
            .filter(|e| e["event"].as_str().is_some_and(|name| SELF_REFUSAL_EVENTS.contains(&name)) && e["team_id"] == team)
            .collect()
    }

    /// Doctor's `return` link (L6) for `team`, run from `seat`'s terminal.
    fn doctor_return_link(&self, seat: &str, team: &str) -> (Value, Res) {
        let res = self.seat_run(seat, &["doctor", "--team", team, "--json"]);
        let link = res.json["links"]
            .as_array()
            .and_then(|links| links.iter().find(|l| l["link"] == "return" || l["id"] == "L6").cloned())
            .unwrap_or(Value::Null);
        (link, res)
    }

    /// Worker `seat` of `team` opens its own per-seat MCP server, with its recorded environment.
    fn worker_mcp(&self, team: &str, seat: &str) -> Mcp {
        let path = self.root.join(".team/runtime/mcp").join(team).join(format!("{seat}.json"));
        let raw = std::fs::read(&path).unwrap_or_else(|e| panic!("fixture: {team}/{seat} has no per-seat MCP config {}: {e}", path.display()));
        let config: Value = serde_json::from_slice(&raw).unwrap();
        let definition = config.pointer("/mcpServers/team_orchestrator").cloned().unwrap_or_else(|| panic!("fixture: no team_orchestrator server in {config}"));
        Mcp::spawn(&definition, &self.seat_env(seat), &self.root)
    }

    /// Worker `seat` replies to `leader` through its MCP `send_message`; returns the receipt.
    fn worker_reply(&self, team: &str, seat: &str, content: &str) -> Value {
        let mut mcp = self.worker_mcp(team, seat);
        mcp.tool("send_message", json!({"to": "leader", "content": content}))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for socket in self.sockets() {
            if socket.exists() {
                let _ = Command::new(&self.tmux).arg("-S").arg(&socket).arg("kill-server").output();
            }
        }
        if let Some(mut reaper) = self.reaper.take() {
            drop(reaper.stdin.take());
            let _ = reaper.wait();
        }
    }
}

/// A minimal newline-delimited JSON-RPC client for `team-agent mcp-server`.
struct Mcp {
    child: Child,
    rx: mpsc::Receiver<Value>,
    next: u64,
}

impl Mcp {
    fn spawn(definition: &Value, base_env: &BTreeMap<String, String>, cwd: &Path) -> Self {
        let mut env = base_env.clone();
        for (k, v) in definition["env"].as_object().into_iter().flatten() {
            env.insert(k.clone(), v.as_str().unwrap_or_default().to_string());
        }
        let args: Vec<String> = definition["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
        let mut child = Command::new(definition["command"].as_str().unwrap())
            .args(&args)
            .current_dir(cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        let mut mcp = Self { child, rx, next: 1 };
        mcp.call("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "tnr-red", "version": "0"}}));
        mcp.notify("notifications/initialized");
        mcp
    }

    fn notify(&mut self, method: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "method": method})).unwrap();
        stdin.flush().unwrap();
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
        stdin.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let frame = self.rx.recv_timeout(left).unwrap_or_else(|_| panic!("mcp {method} timed out"));
            if frame["id"] == json!(id) {
                return frame;
            }
        }
    }

    /// tools/call -> parsed JSON of the first text content block.
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let frame = self.call("tools/call", json!({"name": name, "arguments": arguments}));
        let text = frame.pointer("/result/content/0/text").and_then(Value::as_str).unwrap_or_else(|| panic!("mcp {name}: no text result: {frame}"));
        serde_json::from_str(text).unwrap_or_else(|_| json!({"raw": text, "frame": frame}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A reply the leader actually receives: stored, live, physically submitted to `leader_pane`.
fn assert_live_reply(receipt: &Value, leader_pane: &str, context: &str) {
    assert!(
        receipt["ok"] == true
            && receipt["live"] == true
            && receipt["submission"] == "physical"
            && receipt["pane_id"].as_str() == Some(leader_pane)
            && receipt.get("delivery_error").is_none_or(Value::is_null),
        "{context}: the worker's reply to `leader` must be delivered live to the nested leader's pane {leader_pane} \
         (ok:true, live:true, submission:physical, pane_id:{leader_pane}, no delivery_error). receipt={receipt}"
    );
}

fn friction_in(body: &str) -> Vec<&'static str> {
    RESTART_FRICTION.iter().copied().filter(|needle| body.contains(needle)).collect()
}

// ───────────────────────────── RED ─────────────────────────────

/// R1 incident replica (field 01:25Z): the nested leader restarts the member of the sub-team it
/// stopped, with the field argv. The start is clean and the sub-team is bound to it again.
#[test]
fn r1_nested_leader_restarts_its_stopped_subteam_member_and_rebinds_its_receiver() {
    let fx = Fixture::new("r1");
    let n2 = fx.nested_leader_with_builder();
    let sub = fx.sub();
    let (l6_before, doctor_before) = fx.doctor_return_link("n2", &sub);
    assert_eq!(l6_before["status"], "PASS", "fixture precondition: doctor L6 passes while {sub} is bound to n2: {}", doctor_before.body);
    fx.stop_sub();

    let offset = fx.events_offset();
    let res = fx.restart_builder();
    let friction = friction_in(&res.body);
    assert!(
        res.code == Some(0) && friction.is_empty(),
        "n2 owns {sub} and restarts its stopped member builder; the start must neither fail nor print the field's \
         binding friction {friction:?}. code={:?} receipt={}",
        res.code,
        res.body
    );
    assert_eq!(
        fx.binding(&sub),
        (Some(n2.clone()), Some(n2.clone())),
        "after the restart {sub} must be owned by AND bound to its nested leader n2 {n2} (field: leader_receiver=null): {}",
        fx.team_node(&sub)
    );
    let refusals = fx.refusals_since(offset, &sub);
    assert!(refusals.is_empty(), "the restart must not refuse the nested leader's own pane (field: previous_owner_alive_refused old=new=%247): {refusals:?}");
    let (l6, doctor) = fx.doctor_return_link("n2", &sub);
    assert_eq!(l6["status"], "PASS", "doctor L6 (return path to the leader) must pass after the restart (field: FAIL `leader has no tmux pane`): {}", doctor.body);
}

/// R2 (field 01:31Z..01:48Z): after that restart, the restarted worker's reply reaches the nested
/// leader live, exactly as a reply does before any stop (G3, field 17:32Z).
#[test]
fn r2_worker_reply_after_the_restart_reaches_the_nested_leader_live() {
    let fx = Fixture::new("r2");
    let n2 = fx.nested_leader_with_builder();
    fx.stop_sub();
    let res = fx.restart_builder();
    assert_eq!(res.code, Some(0), "fixture: the restart itself runs to completion: {}", res.body);

    let after = fx.worker_reply(&fx.sub(), "builder", "TNR_REPLY_AFTER_RESTART");
    assert_live_reply(&after, &n2, "after the nested leader restarted builder (field: live:false, not_attempted, `leader has no tmux pane`)");
    let pane_text = fx.capture(&n2);
    assert!(pane_text.contains("TNR_REPLY_AFTER_RESTART"), "the reply must appear in the nested leader's pane {n2}; pane text:\n{pane_text}");
}

/// R3 (field 01:27Z): the recovery doctor recommends. The recorded owner of a stopped sub-team
/// re-binds it with `claim-leader --confirm`; being a worker of its PARENT team is irrelevant.
#[test]
fn r3_nested_owner_reclaims_its_stopped_subteam_with_confirm() {
    let fx = Fixture::new("r3");
    let n2 = fx.nested_leader_with_builder();
    let sub = fx.sub();
    fx.stop_sub();
    let parent_before = fx.binding(&fx.team(2));

    let res = fx.seat_run("n2", &["claim-leader", "--team", &sub, "--confirm", "--json"]);
    assert!(
        res.ok() && !res.body.contains("caller_not_leader_shaped"),
        "n2 is the recorded owner of {sub} and must re-bind it; its worker seat in the parent team must not refuse it \
         (field: caller_not_leader_shaped `pane %247 is registered as worker`). receipt={}",
        res.body
    );
    assert_eq!(fx.binding(&sub), (Some(n2.clone()), Some(n2.clone())), "{sub} must be bound to n2 {n2}: {}", fx.team_node(&sub));
    assert_eq!(fx.binding(&fx.team(2)), parent_before, "re-binding {sub} must not touch the parent team's owner or receiver");
}

/// R4: the recorded owner of a stopped sub-team re-binds it without `--confirm`. There is no other
/// live leader to preempt: the "previous owner" is the caller itself.
#[test]
fn r4_nested_owner_reclaims_its_stopped_subteam_without_preempting_itself() {
    let fx = Fixture::new("r4");
    let n2 = fx.nested_leader_with_builder();
    let sub = fx.sub();
    fx.stop_sub();

    let offset = fx.events_offset();
    let res = fx.seat_run("n2", &["claim-leader", "--team", &sub, "--json"]);
    assert!(
        res.ok() && !res.body.contains("force_confirm_required") && !res.body.contains("previous_owner_alive"),
        "n2 is the recorded owner of {sub}; claiming it is not a takeover and must not demand --confirm. receipt={}",
        res.body
    );
    assert_eq!(fx.binding(&sub), (Some(n2.clone()), Some(n2.clone())), "{sub} must be bound to n2 {n2}: {}", fx.team_node(&sub));
    let refusals = fx.refusals_since(offset, &sub);
    assert!(refusals.is_empty(), "no lease refusal may be logged against the owner's own pane: {refusals:?}");
}

/// R5 (same self-collision without nesting; field echo: team `current`, pane %0, 2026-11-25
/// `previous_owner_alive_refused old=new=%0`): a root leader whose pane shares the workspace tmux
/// server stops its team and restarts the member. The restart re-binds it without `--confirm`.
/// This keeps the fix general: R1 must not be solved for nested leaders only.
#[test]
fn r5_colocated_root_leader_restart_after_stop_rebinds_without_self_collision() {
    let fx = Fixture::new("r5");
    let (socket, leader) = fx.colocated_root_leader();
    let team = format!("tnr{}solo", fx.tag);
    let res = fx.colocated_run(&socket, &leader, &Fixture::start_args("worker", &team));
    assert!(res.ok(), "fixture: the colocated root leader starts worker in {team}: {}", res.body);
    fx.wait_seat(&team, "worker");
    assert_eq!(fx.binding(&team), (Some(leader.clone()), Some(leader.clone())), "fixture precondition: {team} is owned by and bound to {leader}");
    let stopped = fx.colocated_run(&socket, &leader, &["stop", "--team", &team, "--json"]);
    assert!(stopped.ok(), "fixture: the leader stops its own team: {}", stopped.body);

    let offset = fx.events_offset();
    let _ = std::fs::remove_file(fx.dump_path("worker"));
    let res = fx.colocated_run(&socket, &leader, &["start", "worker", "--team", &team]);
    let friction = friction_in(&res.body);
    assert!(
        res.code == Some(0) && friction.is_empty(),
        "the root leader restarts its stopped member; the start must neither fail nor print binding friction {friction:?}. code={:?} receipt={}",
        res.code,
        res.body
    );
    fx.wait_seat(&team, "worker");
    assert_eq!(
        fx.binding(&team),
        (Some(leader.clone()), Some(leader.clone())),
        "after the restart {team} must be bound to its leader {leader} again, without --confirm: {}",
        fx.team_node(&team)
    );
    let refusals = fx.refusals_since(offset, &team);
    assert!(refusals.is_empty(), "the restart must not refuse the leader's own pane: {refusals:?}");
}

// ───────────────────────────── GUARDS ─────────────────────────────

/// G1 GUARD (green on base): the E51 worker-pane guard keeps its purpose. A member seat cannot take
/// the receiver of the team it is a worker of, nor of an ancestor team, even with `--confirm`.
#[test]
fn g1_guard_member_seat_cannot_claim_its_own_or_an_ancestor_team() {
    let fx = Fixture::new("g1");
    let _n2 = fx.nested_leader_with_builder();
    for team in [fx.team(2), fx.team(1)] {
        let before = fx.binding(&team);
        let res = fx.seat_run("n2", &["claim-leader", "--team", &team, "--confirm", "--json"]);
        assert!(!res.ok(), "n2 is a worker of {} and must not claim {team}: {}", fx.team(2), res.body);
        assert_eq!(fx.binding(&team), before, "a refused claim must not move {team}'s owner or receiver");
    }
}

/// G2 GUARD (green on base): a different live pane (n1, the nested leader's own creator) cannot take
/// the nested team's receiver without `--confirm`.
#[test]
fn g2_guard_foreign_live_pane_cannot_take_the_nested_team_without_confirm() {
    let fx = Fixture::new("g2");
    let n2 = fx.nested_leader_with_builder();
    let sub = fx.sub();
    let res = fx.seat_run("n1", &["claim-leader", "--team", &sub, "--json"]);
    assert!(!res.ok(), "n1 is not the owner of {sub}; without --confirm it must be refused: {}", res.body);
    assert_eq!(fx.binding(&sub), (Some(n2.clone()), Some(n2)), "a refused claim must not move {sub}'s owner or receiver");
}

/// G3 GUARD (green on base, field 17:32Z): before any stop, a worker's reply reaches the nested
/// leader live and is visible in its pane. This is the delivery R2 demands after the restart.
#[test]
fn g3_guard_worker_reply_before_any_stop_reaches_the_nested_leader_live() {
    let fx = Fixture::new("g3");
    let n2 = fx.nested_leader_with_builder();
    let receipt = fx.worker_reply(&fx.sub(), "builder", "TNR_REPLY_FIRST_EPOCH");
    assert_live_reply(&receipt, &n2, "first epoch, before any stop");
    let pane_text = fx.capture(&n2);
    assert!(pane_text.contains("TNR_REPLY_FIRST_EPOCH"), "the reply must appear in the nested leader's pane {n2}; pane text:\n{pane_text}");
}
