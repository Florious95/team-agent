// real-machine isolation: each private tmux server starts with env_clear,
// private HOME and a fixture PATH; TEAM_AGENT_WORKSPACE cannot escape this root.
//! Team nesting depth is unbounded: frozen RED suite (stage1-test-opus).
//!
//! Field incident (GraphEngineering workspace, 2026-11-30T14:20Z..14:29Z, runtime 0.6.0/0.6.2).
//! - Topology: root leader (pane %0, team `current`, depth 1) -> seat `reconstruct-leader-gemini`
//!   (pane %239) -> it created team `reconstruct-lead` (depth 2) holding seat
//!   `stereo-reconstruct-leader` (pane %247). That third-tier seat was launched AS A LEADER and
//!   was told to start its own teammates in the same workspace.
//! - Every real attempt failed. Three times with
//!   `team nesting depth limit exceeded: parent_team_key=reconstruct-lead parent_depth=2 max_depth=2`
//!   (fresh team names, plain flags, and a `--role-file` start alike), once with the owner gate
//!   (`team_owner_mismatch` / `sticky_bind_collision`, recovery hint `team-agent claim-leader --confirm`)
//!   when it tried its own team, and once with `invalid_caller_tuple` after it stripped env vars.
//! - Five `--dry-run` calls on the same paths all answered `ok:true` ("creates team X led by this
//!   leader"), so the seat kept retrying.
//!
//! Root cause: the hard-coded admission `team_depth > 2` in
//! `lifecycle/launch/quick_start.rs` (`max_depth=2`, introduced in 0.3.3). A seat in a depth-2
//! team has no legal same-workspace path to a teammate: a new sub-team is depth 3 (refused),
//! and its own team and every ancestor team are owned by someone else (owner gate).
//!
//! User directive (2026-11-30): "remove the team nesting depth limit". Nested leaders at depth 3,
//! 4, 5 ... start child teams, own them and manage them, while the orthogonal invariants stay:
//! scoped owner binding, no re-parenting or cycles, caller tuple integrity, subtree-only teardown.
//!
//!   N1 incident replica: the depth-2 seat starts a teammate in a new sub-team (depth 3). The
//!      dry-run agrees with the real start and has no side effects; the new team is owned by the
//!      creating seat and no ancestor's owner moves.
//!   N2 the depth-3 team's creator manages it: adds a seat from a role file, sends to a member,
//!      stops one member without touching the rest.
//!   N3 every level through depth 6 starts in the previous live seat. Verify the
//!      recorded depth, parent and owner without inheriting any framework identity.
//!      and the seat's own team still refuse it, and nothing is re-parented.
//!   N4 a mid-level leader stops its own sub-team: the whole subtree below it goes down, the
//!      ancestors and the calling seat stay up.
//!   N5 the owner-gate refusal a member seat receives does not tell it to preempt the owner
//!      (`claim-leader`) or to edit its environment (`unset TEAM_AGENT_*`).
//!   N6 sibling defect: a seat never inherits the root leader's leader-only identity through
//!      the workspace tmux server's environment, so its own caller tuple stays valid.
//!   G1 GUARD (green on base): the depth-2 control of N1/N2. It proves the fixture and the
//!      management verbs work at the depth the base already admits.
//!   G2 GUARD (green on base): scoped owner binding. A member seat cannot add seats to the team
//!      it belongs to or to an ancestor team; no owner, parent or depth changes.
//!   G3 a real worker cannot borrow a live sibling pane.
//!   P1 a reused pane number only locates: records whose process is not the caller's, in any
//!      team or seat state (crashed, failed, removed, stale leader), neither identify nor conflict.
//!   P2 an unbound team tool refusal keeps its fields and names one of four reasons.
//!   P3 a seat is recorded before its provider starts on create, add, restart and team restart;
//!      a seat that cannot be recorded never starts and leaves no pane or waiting process.
//!   TA-1 (Issue #674) a seat that leads a team in ANOTHER workspace sends to it as its leader.
//!      M50: every other named team is reachable too, signed as the member; the selected team's
//!      binding only decides the signature, and doctor L5 agrees with send.
//!
//! Commands originate inside long-lived private tmux terminals, not from replayed environments.
#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use serde_json::Value;
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const DEPTH_REFUSAL: &str = "nesting depth limit";
const TERMINAL_TEAM_STATUSES: &[&str] = &["shutdown", "stopped", "archived", "terminal", "down"];
const MODEL: &str = "claude-haiku-5-5";

// ───────────────────────────── fixture ─────────────────────────────

fn scratch_root(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = if Path::new("/private/tmp").is_dir() { "/private/tmp" } else { "/tmp" };
    let root = PathBuf::from(base).join(format!(
        "ta-tnd-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["home", "tt", "envdump", "stub", "roles"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    root.canonicalize().unwrap()
}

fn text(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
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

/// Own-group reaper on a stdin lifeline (same machinery as the frozen stop suites).
const REAPER: &str = r#"trap '' INT HUP TERM; cat >/dev/null
M="--workspace $1"; export M
for pass in 1 2 3; do
  for p in $(/bin/ps -axww -o pid=,command= | /usr/bin/awk 'index($0 " ", ENVIRON["M"] " ") || index($0 " ", ENVIRON["M"] "/wsb ") {print $1}'); do kill -KILL "$p" 2>/dev/null; done
  for s in "$1"/tt/tmux-*/* "$1"/c.sock; do [ -S "$s" ] && "$2" -S "$s" kill-server >/dev/null 2>&1; done
  sleep 0.3
done
[ -n "$3" ] || rm -rf "$1""#;

/// The provider runs test requests inside its actual tmux pane.
fn stub_claude(dump_dir: &Path) -> String {
    format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.322 (Claude Code)'; exit 0; fi
id="$TMUX_PANE"
# Each workspace has its own tmux server, so pane numbers repeat across them.
case "$PWD" in */wsb) id="wsb$TMUX_PANE";; esac
if [ "$1" = "--fixture-root" ]; then id=root; fi
/usr/bin/perl -e 'open(my $f, ">", $ARGV[0]) or exit 0; for my $k (sort keys %ENV) {{ print $f "$k=$ENV{{$k}}\0" }} close $f; rename $ARGV[0], $ARGV[1]' "{dump}/$id.env.tmp.$$" "{dump}/$id.env"
printf 'Claude Code\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n'
exec /usr/bin/perl -e '
$0 = "claude";
my $queue = $ARGV[0];
while (1) {{
    if (rename "$queue.ready", "$queue.sh") {{ system("/bin/sh", "$queue.sh"); }}
    select undef, undef, undef, 0.05;
}}' "{dump}/$id"
"#,
        dump = dump_dir.display()
    )
}

/// Leader-only identity keys and the values the N6 root leader carries (the field root
/// leader's process had exactly these keys).
const LEADER_ONLY_ENV: &[(&str, &str)] = &[
    ("TEAM_AGENT_LEADER_PROVIDER", "fake"),
    ("TEAM_AGENT_LEADER_SESSION_UUID", "tndrootleadersessionuuid"),
];

#[derive(Clone, Copy, PartialEq)]
enum RootIdentity {
    Clean,
    LeaderEnv,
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
        Self::with_root(label, RootIdentity::Clean)
    }

    fn with_root(label: &str, root_identity: RootIdentity) -> Self {
        let serial = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = scratch_root(label);
        let home = root.join("home");
        let tmux_tmpdir = root.join("tt");
        let tag: String = label.chars().filter(char::is_ascii_alphanumeric).take(6).collect();
        let stub = root.join("stub");
        for provider in ["pi", "codex"] {
            std::fs::write(
                stub.join(provider),
                format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 0.70.0; exit 0; fi\necho \"tnd stub {provider} must not launch: $*\" >&2\nexit 3\n"),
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
            .arg("tnd-reaper")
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
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_team-agent"), stub.join("team-agent"))
            .unwrap();
        let mut command = Command::new(&tmux);
        command.env_clear();
        if root_identity == RootIdentity::LeaderEnv {
            command.envs(LEADER_ONLY_ENV.iter().copied());
        }
        let created = command
            .args(["-u", "-S"])
            .arg(&caller_socket)
            .args(["-f", "/dev/null", "new-session", "-d", "-s", "fixture-root-leader", "-c"])
            .arg(&root)
            .args(["-P", "-F", "#{pane_id}", "exec claude --fixture-root"])
            .env("HOME", &home)
            .env("TMUX_TMPDIR", &tmux_tmpdir)
            .env("TMPDIR", &root)
            .env("SHELL", "/bin/sh")
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    stub.display(),
                    tmux.parent().unwrap().display()
                ),
            )
            .output()
            .unwrap();
        assert!(
            created.status.success(),
            "fixture caller failed: {}",
            text(&created)
        );
        let caller_pane = String::from_utf8(created.stdout)
            .unwrap()
            .trim()
            .to_string();
        Self {
            reaper: Some(reaper),
            _serial: serial,
            root,
            home,
            tmux_tmpdir,
            tag,
            tmux,
            caller_socket,
            caller_pane,
        }
    }

    /// Team key for level `k` of this fixture.
    fn team(&self, k: usize) -> String {
        format!("tnd{}l{k}", self.tag)
    }

    fn queue(&self, seat: &str) -> PathBuf {
        let pane = if seat == "root" {
            "root".to_owned()
        } else {
            let level = seat.strip_prefix('n').unwrap().parse().unwrap();
            self.seat_pane(&self.team(level), seat)
        };
        self.root.join("envdump").join(pane)
    }

    /// The environment the seat's own provider process received, exactly as recorded.
    fn seat_env(&self, seat: &str) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let path = self.queue(seat).with_extension("env");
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
        // Hermeticity: the provider must never reach the real HOME or the real tmux tmpdir.
        assert_eq!(
            env.get("HOME").map(String::as_str),
            Some(self.home.to_str().unwrap()),
            "fixture precondition: seat {seat} must inherit the hermetic HOME; env={env:?}"
        );
        env
    }

    fn request(&self, seat: &str, command: &str) -> Res {
        self.request_at(&self.queue(seat), command)
    }

    /// Run inside the provider whose pane is `pane`; queues are keyed by pane.
    fn pane_request(&self, pane: &str, command: &str) -> Res {
        self.request_at(&self.root.join("envdump").join(pane), command)
    }

    fn request_at(&self, path: &Path, command: &str) -> Res {
        let code = path.with_extension("code");
        let _ = std::fs::remove_file(&code);
        let script = format!(
            "{{ {command}; }} > {0}.out 2> {0}.err\necho $? > {0}.tmp\nmv {0}.tmp {0}.code\n",
            path.display()
        );
        std::fs::write(path.with_extension("new"), script).unwrap();
        std::fs::rename(path.with_extension("new"), path.with_extension("ready")).unwrap();
        await_result(path, command)
    }
}

/// Wait for the `<path>.code/.out/.err` triple a request script writes.
fn await_result(path: &Path, command: &str) -> Res {
    let code = path.with_extension("code");
    let deadline = Instant::now() + Duration::from_secs(90);
    while !code.exists() {
        assert!(Instant::now() < deadline, "no response: {} {command}", path.display());
        std::thread::sleep(Duration::from_millis(50));
    }
    let code = std::fs::read_to_string(code).unwrap().trim().parse().unwrap();
    let stdout = std::fs::read_to_string(path.with_extension("out")).unwrap();
    let body = format!("{stdout}{}", std::fs::read_to_string(path.with_extension("err")).unwrap());
    assert!(code != 101 && !body.contains("panicked at"), "CLI crashed: {body}");
    Res {
        code: Some(code),
        json: serde_json::from_str(&stdout).unwrap_or(Value::Null),
        body,
    }
}

impl Fixture {
    fn root_run(&self, args: &[&str]) -> Res {
        self.seat_run("root", args)
    }

    fn seat_run(&self, seat: &str, args: &[&str]) -> Res {
        let args = args
            .iter()
            .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" ");
        self.request(seat, &format!("team-agent {args} --workspace ."))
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

    /// Wait until `team/seat` is a running row with a live pane and its provider has started.
    fn wait_seat(&self, team: &str, seat: &str) {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let row = self.row(team, seat);
            let pane = row["pane_id"].as_str().map(str::to_string);
            if row["status"] == "running"
                && pane.as_deref().is_some_and(|p| self.pane_alive(p))
                && self
                    .root
                    .join("envdump")
                    .join(pane.unwrap())
                    .with_extension("env")
                    .exists()
            {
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

    /// Level 1: the root leader starts seat `n1` in team T1.
    fn start_level1(&self) {
        let team = self.team(1);
        let res = self.root_run(&Self::start_args("n1", &team));
        assert!(res.ok(), "fixture: root leader must start n1 in {team}: {}", res.body);
        self.wait_seat(&team, "n1");
    }

    /// Level k >= 2: seat n(k-1) starts seat nk in a new team Tk from its own terminal.
    fn start_level(&self, k: usize) -> Res {
        let team = self.team(k);
        let parent_seat = format!("n{}", k - 1);
        let seat = format!("n{k}");
        let res = self.seat_run(&parent_seat, &Self::start_args(&seat, &team));
        if res.ok() {
            self.wait_seat(&team, &seat);
        }
        res
    }

    /// Build T1..T(depth). Levels 1 and 2 are fixture preconditions (the base admits them);
    /// deeper levels are contract assertions.
    fn chain(&self, depth: usize) {
        self.start_level1();
        for k in 2..=depth {
            let res = self.start_level(k);
            let refused_by_depth = res.body.contains(DEPTH_REFUSAL);
            if k == 2 {
                assert!(res.ok(), "fixture: depth-1 seat n1 must start n2 in a depth-2 team (the base admits it): {}", res.body);
            } else {
                assert!(
                    res.ok() && !refused_by_depth,
                    "seat n{} (team depth {}) must start n{k} in a new depth-{k} team; nesting depth is unbounded. \
                     refused_by_depth={refused_by_depth} code={:?} receipt={}",
                    k - 1,
                    k - 1,
                    res.code,
                    res.body
                );
            }
        }
    }

    fn assert_level_recorded(&self, k: usize) {
        let team = self.team(k);
        let node = self.team_node(&team);
        assert_eq!(node["team_depth"].as_u64(), Some(k as u64), "teams.{team}.team_depth must be {k}: {node}");
        if k == 1 {
            assert!(node.get("parent_team_key").is_none_or(Value::is_null), "the root team has no parent: {node}");
        } else {
            let parent = self.team(k - 1);
            assert_eq!(node["parent_team_key"].as_str(), Some(parent.as_str()), "teams.{team}.parent_team_key must be {parent}: {node}");
        }
    }

    /// The pane that created level k: the caller pane for T1, seat n(k-1)'s pane otherwise.
    fn creator_pane(&self, k: usize) -> String {
        if k == 1 {
            self.caller_pane.clone()
        } else {
            self.seat_pane(&self.team(k - 1), &format!("n{}", k - 1))
        }
    }

    fn assert_level_owned_by_creator(&self, k: usize) {
        let team = self.team(k);
        let creator = self.creator_pane(k);
        assert_eq!(
            self.owner_pane(&team).as_deref(),
            Some(creator.as_str()),
            "teams.{team}.team_owner.pane_id must be its creator's pane {creator}: {}",
            self.team_node(&team)
        );
        assert_eq!(
            self.receiver_pane(&team).as_deref(),
            Some(creator.as_str()),
            "teams.{team}.leader_receiver.pane_id must be its creator's pane {creator}: {}",
            self.team_node(&team)
        );
    }

    /// Owner, parent and depth of every level, for before/after comparison.
    fn topology(&self, depth: usize) -> Vec<(Option<String>, Value, Value)> {
        (1..=depth)
            .map(|k| {
                let node = self.team_node(&self.team(k));
                (self.owner_pane(&self.team(k)), node["parent_team_key"].clone(), node["team_depth"].clone())
            })
            .collect()
    }

    fn write_role(&self, name: &str) -> PathBuf {
        let path = self.root.join("roles").join(format!("{name}.md"));
        std::fs::write(&path, format!("---\nprovider: claude\nmodel: {MODEL}\ndangerously_skip_permissions: true\n---\nI am {name}. I wait for work.\n")).unwrap();
        path
    }

    fn station_dir(&self, team: &str) -> PathBuf {
        self.root.join(".team/station-v1").join(team)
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

fn preempts_or_edits_env(body: &str) -> Vec<&'static str> {
    ["claim-leader", "unset TEAM_AGENT", "env -u TEAM_AGENT"].into_iter().filter(|needle| body.contains(needle)).collect()
}

// ───────────────────────────── RED ─────────────────────────────

/// N1 incident replica: the depth-2 seat (the incident's `stereo-reconstruct-leader`) starts a
/// teammate in a new sub-team. The dry-run agrees and has no side effects.
#[test]
fn n1_depth2_seat_starts_a_teammate_in_a_new_depth3_subteam() {
    let fx = Fixture::new("n1");
    fx.chain(2);
    let t2 = fx.team(2);
    let t3 = fx.team(3);
    let before_panes = fx.live_panes();
    let before_t2_owner = fx.owner_pane(&t2);
    let before_t1_owner = fx.owner_pane(&fx.team(1));

    let mut dry_args = Fixture::start_args("n3", &t3);
    dry_args.push("--dry-run");
    let dry = fx.seat_run("n2", &dry_args);
    assert!(dry.ok(), "dry-run from the depth-2 seat must plan the depth-3 start: {}", dry.body);
    assert!(fx.team_node(&t3).is_null(), "dry-run must not write teams.{t3}: {}", fx.team_node(&t3));
    assert_eq!(fx.live_panes(), before_panes, "dry-run must not create panes");
    assert!(!fx.station_dir(&t3).exists(), "dry-run must not create {}", fx.station_dir(&t3).display());

    let real = fx.start_level(3);
    assert!(
        real.ok() && !real.body.contains(DEPTH_REFUSAL),
        "the real start must match the dry-run: a depth-2 seat starts n3 in new team {t3} (depth 3). code={:?} receipt={}",
        real.code,
        real.body
    );
    fx.assert_level_recorded(3);
    fx.assert_level_owned_by_creator(3);
    assert_eq!(fx.owner_pane(&t2), before_t2_owner, "creating {t3} must not move the owner of the parent team {t2}");
    assert_eq!(fx.owner_pane(&fx.team(1)), before_t1_owner, "creating {t3} must not move the owner of the root team");
    assert!(fx.pane_alive(&fx.seat_pane(&t2, "n2")), "the creating seat n2 keeps running");
}

/// N2: the creator of a depth-3 team manages it on its own: adds a seat from a role file,
/// sends to a member and stops one member.
#[test]
fn n2_depth3_team_creator_manages_its_own_team() {
    let fx = Fixture::new("n2");
    fx.chain(3);
    let t3 = fx.team(3);
    let role = fx.write_role("helper");
    let role = role.to_str().unwrap();

    let added = fx.seat_run("n2", &["start", "helper", "--team", &t3, "--role-file", role, "--json"]);
    assert!(added.ok(), "n2 owns {t3} and must add seat helper from a role file: {}", added.body);
    fx.wait_seat(&t3, "helper");

    let sent = fx.seat_run("n2", &["send", "n3", "TND_PING_DEPTH3", "--team", &t3, "--json"]);
    assert!(sent.ok(), "n2 must send to its own member n3 in {t3}: {}", sent.body);

    let n3_pane = fx.seat_pane(&t3, "n3");
    let stopped = fx.seat_run("n2", &["stop", "helper", "--team", &t3, "--json"]);
    assert!(stopped.ok(), "n2 must stop its own member helper in {t3}: {}", stopped.body);
    assert_eq!(fx.row(&t3, "helper")["status"], "stopped", "helper row must be stopped: {}", fx.row(&t3, "helper"));
    assert_eq!(fx.row(&t3, "n3")["status"], "running", "stopping helper leaves n3 running: {}", fx.row(&t3, "n3"));
    assert!(fx.pane_alive(&n3_pane), "stopping helper leaves n3's pane alive");
}

/// N3: each level creates the next in its own terminal.
#[test]
fn n3_unbounded_chain_to_depth6_records_parentage_ownership_without_environment_identity() {
    const DEPTH: usize = 6;
    let fx = Fixture::new("n3");
    fx.chain(DEPTH);
    for k in 1..=DEPTH {
        fx.assert_level_recorded(k);
        fx.assert_level_owned_by_creator(k);
        let team = fx.team(k);
        let seat = format!("n{k}");
        let env = fx.seat_env(&seat);
        let pane = fx.seat_pane(&team, &seat);
        assert_eq!(
            env.get("TMUX_PANE").map(String::as_str),
            Some(pane.as_str())
        );
        for key in [
            "TEAM_AGENT_OWNER_TEAM_ID",
            "TEAM_AGENT_WORKSPACE",
            "TEAM_AGENT_AGENT_ID",
            "TEAM_AGENT_ID",
            "TEAM_AGENT_CALLER_PROVIDER",
            "TEAM_AGENT_CALLER_PANE_ID",
            "TEAM_AGENT_CALLER_TMUX_ENDPOINT",
        ] {
            assert!(!env.contains_key(key), "{seat} inherited {key}");
        }
    }

    // Orthogonal invariants at depth 6: no adoption into an ancestor or into the seat's own team.
    let before = fx.topology(DEPTH);
    let deepest = format!("n{DEPTH}");
    for target in [fx.team(1), fx.team(3), fx.team(DEPTH)] {
        let res = fx.seat_run(&deepest, &Fixture::start_args("intruder", &target));
        assert!(!res.ok(), "{deepest} is not the owner of {target} and must be refused: {}", res.body);
        assert!(fx.row(&target, "intruder").is_null(), "refused start must not add a seat to {target}");
    }
    assert_eq!(fx.topology(DEPTH), before, "refused starts must not change any owner, parent or depth");
}

/// N4: a mid-level leader stops its own sub-team. Its whole subtree goes down; it and its
/// ancestors stay up.
#[test]
fn n4_mid_level_leader_stop_reaps_exactly_its_subtree() {
    const DEPTH: usize = 5;
    let fx = Fixture::new("n4");
    fx.chain(DEPTH);
    let doomed: Vec<(String, String, String)> = (3..=DEPTH)
        .map(|k| {
            let team = fx.team(k);
            let seat = format!("n{k}");
            let pane = fx.seat_pane(&team, &seat);
            (team, seat, pane)
        })
        .collect();
    let kept: Vec<(String, String, String)> = (1..=2)
        .map(|k| {
            let team = fx.team(k);
            let seat = format!("n{k}");
            let pane = fx.seat_pane(&team, &seat);
            (team, seat, pane)
        })
        .collect();

    let t3 = fx.team(3);
    let res = fx.seat_run("n2", &["stop", "--team", &t3, "--json"]);
    assert!(res.ok(), "n2 owns {t3} and must stop it with its descendants: {}", res.body);
    for (team, seat, pane) in &doomed {
        assert_eq!(fx.row(team, seat)["status"], "stopped", "{team}/{seat} must be stopped: {}", fx.row(team, seat));
        assert!(!fx.pane_alive(pane), "{team}/{seat} pane {pane} must be gone");
        let status = fx.team_node(team)["status"].as_str().unwrap_or_default().to_string();
        assert!(TERMINAL_TEAM_STATUSES.contains(&status.as_str()), "teams.{team}.status must be terminal, got {status:?}");
    }
    for (team, seat, pane) in &kept {
        assert_eq!(fx.row(team, seat)["status"], "running", "{team}/{seat} is outside the stopped subtree: {}", fx.row(team, seat));
        assert!(fx.pane_alive(pane), "{team}/{seat} pane {pane} must stay alive");
        let status = fx.team_node(team)["status"].as_str().unwrap_or_default().to_string();
        assert!(!TERMINAL_TEAM_STATUSES.contains(&status.as_str()), "teams.{team} is outside the stopped subtree, got {status:?}");
    }
}

/// N5: a member seat that tries to add a teammate to the team it belongs to is refused, and the
/// refusal does not steer it to preempt the owner or to edit its environment (the incident hint
/// was `team-agent claim-leader --confirm`, and later `unset TEAM_AGENT_CALLER_*`).
#[test]
fn n5_member_refusal_never_recommends_preemption_or_env_edits() {
    let fx = Fixture::new("n5");
    fx.chain(2);
    let t2 = fx.team(2);
    let res = fx.seat_run("n2", &Fixture::start_args("investigator", &t2));
    assert!(!res.ok(), "precondition: n2 does not own {t2}: {}", res.body);
    let hits = preempts_or_edits_env(&res.body);
    assert!(
        hits.is_empty(),
        "a member seat's owner-gate refusal must not recommend {hits:?}; the legal path is a sub-team the seat owns. receipt={}",
        res.body
    );
}

/// N6 (sibling defect found while building this fixture; field-latent): a workspace tmux
/// server born from a leader process inherits that process environment, and every seat pane
/// inherits the server's. `worker_spawn_env` drops leader-only keys from the map it passes, but
/// never unsets them, so the seat still sees the leader's identity. Its caller tuple is then
/// "caller + explicit leader" and every sub-team start it issues is `invalid_caller_tuple`.
/// Trigger in the field: a root leader (env has TEAM_AGENT_LEADER_PROVIDER, like pane %0) whose
/// `team-agent start` is the first to need a workspace tmux server (a fresh or external
/// workspace, or a server that died).
#[test]
fn n6_seat_never_inherits_leader_only_identity_from_the_tmux_server() {
    let fx = Fixture::with_root("n6", RootIdentity::LeaderEnv);
    fx.start_level1();
    let env = fx.seat_env("n1");
    let leaked: Vec<String> = LEADER_ONLY_ENV
        .iter()
        .filter(|(key, value)| env.get(*key).map(String::as_str) == Some(*value))
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    assert!(leaked.is_empty(), "seat n1's process inherited the root leader's identity {leaked:?}; env={env:?}");
    let res = fx.start_level(2);
    assert!(
        res.ok() && !res.body.contains("invalid_caller_tuple"),
        "seat n1 must start n2 in a sub-team from its real pane: {}",
        res.body
    );
}

// ───────────────────────────── GUARDS ─────────────────────────────

/// G1 GUARD: the depth-2 control of N1/N2 (green on base). The depth-1 seat creates and
/// manages a depth-2 team with the same verbs N1/N2 use one level deeper.
#[test]
fn g1_guard_depth1_seat_creates_and_manages_a_depth2_team() {
    let fx = Fixture::new("g1");
    fx.chain(2);
    fx.assert_level_recorded(2);
    fx.assert_level_owned_by_creator(2);
    let t2 = fx.team(2);
    let role = fx.write_role("helper");
    let role = role.to_str().unwrap();
    let added = fx.seat_run("n1", &["start", "helper", "--team", &t2, "--role-file", role, "--json"]);
    assert!(added.ok(), "n1 owns {t2} and adds helper from a role file: {}", added.body);
    fx.wait_seat(&t2, "helper");
    let sent = fx.seat_run("n1", &["send", "n2", "TND_PING_DEPTH2", "--team", &t2, "--json"]);
    assert!(sent.ok(), "n1 sends to its own member n2: {}", sent.body);
    let stopped = fx.seat_run("n1", &["stop", "helper", "--team", &t2, "--json"]);
    assert!(stopped.ok(), "n1 stops its own member helper: {}", stopped.body);
    assert_eq!(fx.row(&t2, "helper")["status"], "stopped");
    assert_eq!(fx.row(&t2, "n2")["status"], "running");
}

/// G2 GUARD: scoped owner binding (green on base). A member seat cannot add seats to its own
/// team or to an ancestor team, and nothing is re-parented or re-owned.
#[test]
fn g2_guard_member_seat_cannot_adopt_into_its_own_or_an_ancestor_team() {
    let fx = Fixture::new("g2");
    fx.chain(2);
    let before = fx.topology(2);
    for target in [fx.team(2), fx.team(1)] {
        let res = fx.seat_run("n2", &Fixture::start_args("extra", &target));
        assert!(!res.ok(), "n2 does not own {target} and must be refused: {}", res.body);
        assert!(fx.row(&target, "extra").is_null(), "refused start must not add a seat to {target}");
    }
    assert_eq!(fx.topology(2), before, "refused starts must not change any owner, parent or depth");
    assert!(fx.pane_alive(&fx.seat_pane(&fx.team(1), "n1")) && fx.pane_alive(&fx.seat_pane(&fx.team(2), "n2")));
}

/// The server starts under the real worker and handles multiple requests.
#[test]
fn worker_cli_and_mcp_reply_to_their_own_leader_without_exported_identity() {
    let fx = Fixture::new("rpc");
    fx.start_level1();
    let team = fx.team(1);
    let sent = fx.root_run(&["send", "n1", "NATIVE_REQUEST", "--team", &team, "--json"]);
    assert!(sent.ok(), "{}", sent.body);
    let reply = fx.seat_run(
        "n1",
        &["send", "leader", "NATIVE_REPLY", "--team", &team, "--json"],
    );
    assert!(reply.ok(), "{}", reply.body);
    let rpc = fx.request("n1", r#"team-agent mcp-server --workspace . <<'FRAMES'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_team_status","arguments":{}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"leader","content":"NOT_MY_NAME","agent_id":"other"}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_team_status","arguments":{"team_id":"another"}}}
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"leader","content":"MCP_REPLY","mailbox":true}}}
FRAMES
:"#);
    let responses: Vec<Value> = rpc
        .body
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(responses.len(), 5, "{}", rpc.body);
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "team_orchestrator"
    );
    assert!(
        responses[1]["result"].to_string().contains("n1"),
        "{}",
        rpc.body
    );
    for (i, response) in responses.iter().enumerate().skip(1) {
        assert_eq!(response["id"], i + 1);
        assert_eq!(
            response["result"]["isError"],
            matches!(i, 2 | 3),
            "{response}"
        );
    }
    let inbox = fx.root_run(&["inbox", "leader", "--team", &team, "--json"]);
    let rows = inbox.json["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{}", inbox.body));
    for marker in ["NATIVE_REPLY", "MCP_REPLY"] {
        assert_eq!(
            rows.iter()
                .filter(|m| m["sender"] == "n1" && m["content"] == marker)
                .count(),
            1,
            "{}",
            inbox.body
        );
    }
    assert!(!inbox.body.contains("NOT_MY_NAME"));
    let env = fx.seat_env("n1");
    assert!(!env.contains_key("TEAM_AGENT_ID") && !env.contains_key("TEAM_AGENT_OWNER_TEAM_ID"));
}

// The live worker is launched by the normal CLI. Only the additional team
// record is synthetic; use the actual worker's endpoint and pane number.
fn add_pane_overlap(fx: &Fixture, team: &str, status: &str, pid: u32) {
    let mut state = fx.state();
    let active = &state["teams"][fx.team(1)];
    let mut row = active["agents"]["n1"].clone();
    row["owner_team_id"] = team.into();
    row["status"] = status.into();
    row["pane_pid"] = pid.into();
    row.as_object_mut().unwrap().remove("pane_birth_identity");
    state["teams"][team] = serde_json::json!({
        "status": if status == "stopped" { "shutdown" } else { "alive" },
        "tmux_socket": active["tmux_socket"],
        "agents": { "n1": row }
    });
    std::fs::write(
        team_agent::state::persist::runtime_state_path(&fx.root),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
}

fn reused_pane() -> Fixture {
    let fx = Fixture::new("reuse");
    fx.start_level1();
    let mut old = Command::new("/usr/bin/true").spawn().unwrap();
    assert!(old.wait().unwrap().success());
    assert_ne!(fx.row(&fx.team(1), "n1")["pane_pid"], old.id());
    // Before and after the live row in team-key order.
    for team in ["archive", "yesterday"] {
        add_pane_overlap(&fx, team, "stopped", old.id());
    }
    fx
}

const REPLY_RPC: &str = r#"echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"leader","content":"hello","mailbox":true}}}' | team-agent mcp-server --workspace ."#;
const REPLY_CLI: &str = "team-agent send leader hello --mailbox --json";

fn check_current_sender(fx: &Fixture, receipt: &Value) {
    assert_eq!(receipt["status"], "stored", "{receipt}");
    let inbox = team_agent::inbox_store::read(&fx.root, "leader", 10, Some(&fx.team(1))).unwrap();
    let rows = inbox["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{inbox}");
    assert_eq!(rows[0]["message_id"], receipt["message_id"]);
    assert_eq!(rows[0]["team"], fx.team(1));
    assert_eq!(rows[0]["sender"], "n1");
    assert_eq!(rows[0]["content"], "hello");
}

#[test]
fn reused_pane_first_mcp_call_binds_the_new_worker() {
    let fx = reused_pane();
    let call = fx.request("n1", REPLY_RPC);
    assert_eq!(call.json["result"]["isError"], false, "{}", call.body);
    let text = call.json["result"]["content"][0]["text"].as_str().unwrap();
    check_current_sender(&fx, &serde_json::from_str(text).unwrap());
}

#[test]
fn reused_pane_cli_send_stays_scoped_to_the_new_worker() {
    let fx = reused_pane();
    let sent = fx.request("n1", &format!("{REPLY_CLI} --team {}", fx.team(1)));
    assert!(sent.ok(), "exit {:?}: {}", sent.code, sent.body);
    check_current_sender(&fx, &sent.json);
}

fn assert_both_refused(fx: &Fixture, seat: &str, prefix: &str) {
    let rpc = fx.request(seat, &format!("{prefix}{REPLY_RPC}"));
    assert_eq!(rpc.json["result"]["isError"], true, "{}", rpc.body);
    let reason: Value =
        serde_json::from_str(rpc.json["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_unbound_refusal(
        &reason,
        "caller conflicts with a team record or could not be verified; the next call checks again",
    );
    let cli = fx.request(seat, &format!("{prefix}{REPLY_CLI} --team {}", fx.team(1)));
    assert_eq!(cli.code, Some(2), "{}", cli.body);
    assert!(cli.body.contains("invalid_caller_tuple"), "{}", cli.body);
    assert!(!fx.root.join(".team/inbox").exists());
}

#[test]
fn reused_pane_live_conflicts_and_a_related_stopped_seat_still_refuse() {
    let fx = Fixture::new("clash");
    fx.start_level1();
    let current = fx.row(&fx.team(1), "n1")["pane_pid"].as_u64().unwrap();
    let pid = u32::try_from(current).unwrap();
    // A record naming a live process outside this pane is no longer a
    // conflict; see reused_pane_unrelated_records_of_any_state_are_ignored.
    add_pane_overlap(&fx, "other", "running", pid);
    assert_both_refused(&fx, "n1", "");
    add_pane_overlap(&fx, "other", "stopped", pid);
    assert_both_refused(&fx, "n1", "");
}

/// A borrowed pane address grants no seat identity. The team tool server still
/// refuses to capture one; a named send ignores the foreign locator and goes out
/// under the caller's own identity (M32 lock C4).
#[test]
fn reused_pane_cannot_be_borrowed_by_an_unrelated_terminal() {
    let fx = Fixture::new("borrow");
    fx.start_level1();
    let env = fx.seat_env("n1");
    let prefix = format!(
        "export TMUX='{}' TMUX_PANE='{}'; ",
        env["TMUX"], env["TMUX_PANE"]
    );
    let rpc = fx.request("root", &format!("{prefix}{REPLY_RPC}"));
    assert_eq!(rpc.json["result"]["isError"], true, "{}", rpc.body);
    let reason: Value =
        serde_json::from_str(rpc.json["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_unbound_refusal(
        &reason,
        "caller conflicts with a team record or could not be verified; the next call checks again",
    );
    let team = fx.team(1);
    let own = fx.request("root", &format!("team-agent send n1 m32-own --mailbox --json --team {team}"));
    assert!(own.ok(), "control send from the root terminal: {}", own.body);
    let borrowed = fx.request("root", &format!("{prefix}team-agent send n1 m32-borrowed --mailbox --json --team {team}"));
    assert!(borrowed.ok(), "exit {:?}: {}", borrowed.code, borrowed.body);
    assert!(!borrowed.body.contains("invalid_caller_tuple"), "{}", borrowed.body);
    let own_row = stored_row(&fx.root, &team, "n1", "m32-own");
    let borrowed_row = stored_row(&fx.root, &team, "n1", "m32-borrowed");
    assert_eq!(borrowed_row["sender"], own_row["sender"], "the borrowed locator must not change the sender");
    assert_ne!(borrowed_row["sender"], "n1", "{borrowed_row}");
}

/// G3: a real worker cannot act through another live seat's pane.
#[test]
fn g3_guard_member_cannot_borrow_another_seats_pane() {
    let fx = Fixture::new("g3");
    fx.chain(2);
    let ghost = format!("tnd{}ghost", fx.tag);
    let before_panes = fx.live_panes();
    let other = fx.seat_pane(&fx.team(1), "n1");
    let res = fx.request("n2", &format!(
        "export TMUX_PANE={other}; team-agent start investigator --team {ghost} --provider claude --model {MODEL} --bypass true --json --workspace ."
    ));
    assert!(
        !res.ok() && res.body.contains("invalid_caller_tuple"),
        "borrowed seat: {}",
        res.body
    );
    assert!(
        fx.team_node(&ghost).is_null(),
        "refusal must not write teams.{ghost}"
    );
    assert_eq!(
        fx.live_panes(),
        before_panes,
        "refusal must not create panes"
    );
}

// ──────────── identity is the recorded process lifetime ────────────

const HINT_CONFLICT: &str =
    "caller conflicts with a team record or could not be verified; the next call checks again";
const HINT_NO_RECORD: &str = "no team record belongs to this process";
const HINT_AMBIGUOUS: &str = "more than one team could own this process";
const HINT_UNREADABLE: &str = "runtime state could not be read";

/// An unbound refusal keeps every earlier field and adds why nothing was captured.
fn assert_unbound_refusal(reason: &Value, hint: &str) {
    assert_eq!(reason["reason"], "mcp.scope_refused", "{reason}");
    assert_eq!(reason["exc_type"], "IdentityError", "{reason}");
    assert_eq!(reason["status"], "refused", "{reason}");
    assert_eq!(reason["identity_mismatch"], true, "{reason}");
    assert_eq!(reason["tool"], "send_message", "{reason}");
    assert_eq!(reason["expected_agent_id"], "<missing>", "{reason}");
    assert!(reason["provided_agent_id"].is_null(), "{reason}");
    assert_eq!(reason["hint"], hint, "{reason}");
}

fn save_state(fx: &Fixture, state: &Value) {
    std::fs::write(
        team_agent::state::persist::runtime_state_path(&fx.root),
        serde_json::to_vec(state).unwrap(),
    )
    .unwrap();
}

fn exited_pid() -> u32 {
    let mut old = Command::new("/usr/bin/true").spawn().unwrap();
    assert!(old.wait().unwrap().success());
    old.id()
}

/// Team `key` holds a copy of the level-1 n1 row with another state and lifetime.
fn add_team_record(
    fx: &Fixture,
    key: &str,
    team_status: Option<&str>,
    row_status: &str,
    pid: u32,
    birth: Option<&str>,
) {
    let mut state = fx.state();
    let template = state["teams"][fx.team(1)].clone();
    let mut row = template["agents"]["n1"].clone();
    row["owner_team_id"] = key.into();
    row["status"] = row_status.into();
    row["pane_pid"] = pid.into();
    match birth {
        Some(birth) => row["pane_birth_identity"] = birth.into(),
        None => {
            row.as_object_mut().unwrap().remove("pane_birth_identity");
        }
    }
    state["teams"][key] = serde_json::json!({
        "tmux_socket": template["tmux_socket"],
        "agents": { "n1": row }
    });
    if let Some(status) = team_status.or(template["status"].as_str()) {
        state["teams"][key]["status"] = status.into();
    }
    save_state(fx, &state);
}

fn mcp_receipt(res: &Res) -> Value {
    assert_eq!(res.json["result"]["isError"], false, "{}", res.body);
    serde_json::from_str(res.json["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn refusal(res: &Value) -> Value {
    assert_eq!(res["result"]["isError"], true, "{res}");
    serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Exactly one leader-inbox record carries this receipt, from `seat` of `team`.
fn assert_sent_as(fx: &Fixture, team: &str, seat: &str, receipt: &Value, content: &str) {
    let inbox = team_agent::inbox_store::read(&fx.root, "leader", 50, Some(team)).unwrap();
    let rows: Vec<&Value> = inbox["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["message_id"] == receipt["message_id"])
        .collect();
    assert_eq!(rows.len(), 1, "{receipt} {inbox}");
    assert_eq!(rows[0]["team"], team, "{inbox}");
    assert_eq!(rows[0]["sender"], seat, "{inbox}");
    assert_eq!(rows[0]["content"], content, "{inbox}");
}

fn events(fx: &Fixture) -> Vec<Value> {
    std::fs::read_to_string(fx.root.join(".team/logs/events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn server_started(fx: &Fixture, pid: u64) -> Value {
    events(fx)
        .into_iter()
        .find(|event| event["event"] == "mcp.server_started" && event["pid"] == pid)
        .unwrap_or_else(|| panic!("no mcp.server_started event for pid {pid}"))
}

/// Crashed, failed, removed and spawn_failed rows on this pane number, and a
/// record naming a live process outside this pane, belong to other lifetimes.
#[test]
fn reused_pane_unrelated_records_of_any_state_are_ignored() {
    let fx = Fixture::new("anyst");
    fx.start_level1();
    let gone = exited_pid();
    for (key, team_status, row_status, pid) in [
        ("aa-crashed", None, "running", gone),
        ("aa-failed", None, "failed", gone),
        ("zz-removed", None, "removed", gone),
        ("zz-spawn", Some("shutdown"), "spawn_failed", gone),
        ("zz-elsewhere", None, "running", std::process::id()),
    ] {
        add_team_record(&fx, key, team_status, row_status, pid, None);
    }
    let team = fx.team(1);
    let rpc = mcp_receipt(&fx.request("n1", REPLY_RPC));
    assert_sent_as(&fx, &team, "n1", &rpc, "hello");
    let cli = fx.request("n1", &format!("{REPLY_CLI} --team {team}"));
    assert!(cli.ok(), "exit {:?}: {}", cli.code, cli.body);
    assert_sent_as(&fx, &team, "n1", &cli.json, "hello");
}

/// The same PID with a different recorded birth is a recycled process number.
#[test]
fn reused_pane_recycled_pid_with_another_birth_is_ignored() {
    let fx = Fixture::new("birth");
    fx.start_level1();
    let team = fx.team(1);
    let row = fx.row(&team, "n1");
    let pid = u32::try_from(row["pane_pid"].as_u64().unwrap()).unwrap();
    let birth = row["pane_birth_identity"]
        .as_str()
        .unwrap_or_else(|| panic!("fixture: no recorded birth: {row}"));
    add_team_record(
        &fx,
        "other",
        None,
        "running",
        pid,
        Some(&format!("{birth}0")),
    );
    let rpc = mcp_receipt(&fx.request("n1", REPLY_RPC));
    assert_sent_as(&fx, &team, "n1", &rpc, "hello");
    let cli = fx.request("n1", &format!("{REPLY_CLI} --team {team}"));
    assert!(cli.ok(), "exit {:?}: {}", cli.code, cli.body);
    assert_sent_as(&fx, &team, "n1", &cli.json, "hello");
}

/// The worker server dies without a stop and the leader terminal is replaced:
/// a bare start from the reused terminal creates a new team whose first seat
/// reuses the crashed seat's pane number and replies through both entries.
#[test]
fn a_crashed_team_and_its_stale_leader_record_never_block_a_new_team() {
    let fx = Fixture::new("crash");
    fx.start_level1();
    let old = fx.team(1);
    let socket = PathBuf::from(fx.team_node(&old)["tmux_socket"].as_str().unwrap());
    let old_pane = fx.seat_pane(&old, "n1");
    let killed = Command::new(&fx.tmux)
        .arg("-S")
        .arg(&socket)
        .arg("kill-server")
        .output()
        .unwrap();
    assert!(killed.status.success(), "{}", text(&killed));
    for ext in ["env", "out", "err", "code"] {
        let _ = std::fs::remove_file(fx.root.join("envdump").join(&old_pane).with_extension(ext));
    }
    let gone = exited_pid();
    let mut state = fx.state();
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            state["teams"][&old][record]["pane_id"],
            fx.caller_pane.as_str(),
            "fixture: {record}"
        );
        state["teams"][&old][record]["pane_pid"] = gone.into();
        state["teams"][&old][record]
            .as_object_mut()
            .unwrap()
            .remove("pane_birth_identity");
    }
    save_state(&fx, &state);
    let history = fx.team_node(&old);
    assert_eq!(
        history["leader_receiver"]["status"], "attached",
        "fixture: {history}"
    );
    assert!(
        !TERMINAL_TEAM_STATUSES.contains(&history["status"].as_str().unwrap_or("")),
        "fixture: {history}"
    );
    assert_eq!(
        fx.row(&old, "n1")["status"],
        "running",
        "fixture: crashed rows stay running"
    );

    let new = fx.team(2);
    let res = fx.root_run(&Fixture::start_args("n1", &new));
    assert!(
        res.ok(),
        "a stale leader record must not block a bare start: {}",
        res.body
    );
    fx.wait_seat(&new, "n1");
    let pane = fx.seat_pane(&new, "n1");
    assert_eq!(
        pane, old_pane,
        "fixture: the new server reuses the crashed seat's pane number"
    );
    add_team_record(&fx, "zz-failed", None, "failed", gone, None);
    add_team_record(&fx, "zz-removed", None, "removed", gone, None);

    let rpc = mcp_receipt(&fx.pane_request(&pane, REPLY_RPC));
    assert_sent_as(&fx, &new, "n1", &rpc, "hello");
    let cli = fx.pane_request(&pane, &format!("{REPLY_CLI} --team {new}"));
    assert!(cli.ok(), "exit {:?}: {}", cli.code, cli.body);
    assert_sent_as(&fx, &new, "n1", &cli.json, "hello");
    let after = fx.team_node(&old);
    for key in ["status", "leader_receiver", "team_owner", "agents"] {
        assert_eq!(
            after[key], history[key],
            "crashed team record changed: {key}"
        );
    }
}

/// Each tool call runs the `team-agent` found on PATH: the build under test.
fn test_binary_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_team-agent"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// `team-agent mcp-server` started by the test process: no terminal and no seat.
fn outside_send(fx: &Fixture) -> (u64, Value) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args(["mcp-server", "--workspace"])
        .arg(&fx.root)
        .current_dir(&fx.root)
        .env_clear()
        .env("HOME", &fx.home)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", test_binary_dir().display()),
        )
        .env("TMPDIR", &fx.root)
        .env("TMUX_TMPDIR", &fx.tmux_tmpdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = u64::from(child.id());
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05"}}}}"#).unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"send_message","arguments":{{"to":"leader","content":"hello","mailbox":true}}}}}}"#).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let call = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["id"] == 2)
        .unwrap_or_else(|| panic!("no tools/call answer: {}", text(&out)));
    (pid, call)
}

/// Each unbound refusal and its server start name the actual reason.
#[test]
fn unbound_tool_refusals_name_why_no_seat_was_captured() {
    let fx = Fixture::new("hints");
    fx.start_level1();
    let team = fx.team(1);

    let (pid, call) = outside_send(&fx);
    assert_unbound_refusal(&refusal(&call), HINT_NO_RECORD);
    assert_eq!(server_started(&fx, pid)["hint"], HINT_NO_RECORD);

    let mut state = fx.state();
    let lead = state["teams"][&team].clone();
    state["teams"]["zz-twin"] = serde_json::json!({
        "status": lead["status"],
        "workspace": lead["workspace"],
        "tmux_socket": lead["tmux_socket"],
        "leader_receiver": lead["leader_receiver"],
        "team_owner": lead["team_owner"],
        "agents": {}
    });
    save_state(&fx, &state);
    let twin = fx.request("root", REPLY_RPC);
    assert_unbound_refusal(&refusal(&twin.json), HINT_AMBIGUOUS);
    assert!(
        events(&fx)
            .iter()
            .any(|e| e["event"] == "mcp.server_started" && e["hint"] == HINT_AMBIGUOUS),
        "server start did not record {HINT_AMBIGUOUS}"
    );

    std::fs::write(
        team_agent::state::persist::runtime_state_path(&fx.root),
        b"{",
    )
    .unwrap();
    let (pid, call) = outside_send(&fx);
    assert_unbound_refusal(&refusal(&call), HINT_UNREADABLE);
    assert_eq!(server_started(&fx, pid)["hint"], HINT_UNREADABLE);
    assert!(!fx.root.join(".team/inbox").exists());
}

#[test]
fn a_live_conflict_names_its_reason_and_records_it_at_server_start() {
    let fx = Fixture::new("cnfl");
    fx.start_level1();
    let pid = u32::try_from(fx.row(&fx.team(1), "n1")["pane_pid"].as_u64().unwrap()).unwrap();
    add_pane_overlap(&fx, "other", "running", pid);
    assert_both_refused(&fx, "n1", "");
    assert!(
        events(&fx)
            .iter()
            .any(|e| e["event"] == "mcp.server_started" && e["hint"] == HINT_CONFLICT),
        "server start did not record {HINT_CONFLICT}"
    );
}

// ──────────── a seat is recorded before its provider starts ────────────

/// Runs at the provider's first instruction: is this pane already recorded as
/// a seat carried by this process tree? Then it connects to the generated team
/// tool server at once and sends only when the test releases it.
const EARLY_PROBE: &str = r#"
import json, os, subprocess, sys, time
root, pane = sys.argv[1], os.environ['TMUX_PANE']
out = os.path.join(root, 'early', pane.lstrip('%'))
def write(name, value):
    with open(out + '.' + name + '.tmp', 'w') as f:
        json.dump(value, f)
    os.rename(out + '.' + name + '.tmp', out + '.' + name)
chain, pid = [], os.getpid()
while pid > 1 and pid not in chain:
    chain.append(pid)
    ps = subprocess.run(['/bin/ps', '-o', 'ppid=', '-p', str(pid)], capture_output=True, text=True)
    pid = int(ps.stdout.strip() or 0)
try:
    with open(os.path.join('.team', 'runtime', 'state.json')) as f:
        teams = json.load(f).get('teams') or {}
except (OSError, ValueError):
    teams = {}
write('published', [[key, seat, row.get('status')] for key, team in teams.items()
                    for seat, row in (team.get('agents') or {}).items()
                    if row.get('pane_id') == pane and row.get('pane_pid') in chain])
args = sys.argv[2:]
config = args[args.index('--mcp-config') + 1]
with open(config[1:] if config.startswith('@') else config) as f:
    server = json.load(f)['mcpServers']['team_orchestrator']
rpc = subprocess.Popen([server['command']] + list(server.get('args') or []), text=True,
                       env=dict(os.environ, **(server.get('env') or {})),
                       stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def call(i, method, params):
    rpc.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': i, 'method': method, 'params': params}) + '\n')
    rpc.stdin.flush()
    return json.loads(rpc.stdout.readline())
frames = [call(1, 'initialize', {'protocolVersion': '2024-11-05'}), call(2, 'tools/list', {})]
write('listed', {'server_pid': rpc.pid, 'frames': frames})
deadline = time.time() + 300
while not os.path.exists(out + '.go') and time.time() < deadline:
    time.sleep(0.05)
with open(out + '.go') as f:
    marker = f.read().strip()
send = call(3, 'tools/call', {'name': 'send_message', 'arguments': {'to': 'leader', 'content': marker, 'mailbox': True}})
status = call(4, 'tools/call', {'name': 'get_team_status', 'arguments': {}})
write('reply', {'send': send, 'status': status})
rpc.stdin.close()
rpc.wait(timeout=30)
"#;

/// Every later claude launch runs the probe first; its UI appears only after
/// the tool list, as a provider that connects its tools at startup.
fn arm_early(fx: &Fixture) {
    let stub = fx.root.join("stub");
    std::fs::create_dir_all(fx.root.join("early")).unwrap();
    std::fs::write(fx.root.join("early.py"), EARLY_PROBE).unwrap();
    std::fs::rename(stub.join("claude"), stub.join("claude-base")).unwrap();
    let root = fx.root.display();
    std::fs::write(
        stub.join("claude"),
        format!(
            r#"#!/bin/sh
case "$1" in --version|--fixture-root) exec claude-base "$@";; esac
[ -n "$TMUX_PANE" ] || exec claude-base "$@"
python3 -I '{root}/early.py' '{root}' "$@" &
i=0
while [ ! -e '{root}/early/'"${{TMUX_PANE#%}}"'.listed' ] && [ "$i" -lt 600 ]; do sleep 0.05; i=$((i+1)); done
exec claude-base "$@"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        stub.join("claude"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
}

fn early_file(fx: &Fixture, pane: &str, name: &str) -> Value {
    let path = fx
        .root
        .join("early")
        .join(format!("{}.{name}", pane.trim_start_matches('%')));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "probe never wrote {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// The seat existed when its provider started, and the connection opened then
/// messages the leader as this seat without reconnecting.
fn assert_first_connection(fx: &Fixture, team: &str, seat: &str, marker: &str) {
    fx.wait_seat(team, seat);
    let pane = fx.seat_pane(team, seat);
    let published = early_file(fx, &pane, "published");
    assert_eq!(
        published,
        serde_json::json!([[team, seat, "running"]]),
        "{team}/{seat} provider started before its seat was recorded on {pane}"
    );
    let server = early_file(fx, &pane, "listed")["server_pid"]
        .as_u64()
        .unwrap();
    std::fs::write(
        fx.root
            .join("early")
            .join(format!("{}.go", pane.trim_start_matches('%'))),
        marker,
    )
    .unwrap();
    let reply = early_file(fx, &pane, "reply");
    let receipt = mcp_receipt(&Res {
        code: Some(0),
        json: reply["send"].clone(),
        body: reply.to_string(),
    });
    assert_sent_as(fx, team, seat, &receipt, marker);
    assert_eq!(reply["status"]["result"]["isError"], false, "{reply}");
    let started = server_started(fx, server);
    assert_eq!(started["agent_id"], seat, "{started}");
    assert_eq!(started["owner_team_id"], team, "{started}");
}

#[test]
fn first_connection_works_for_the_seat_that_creates_a_team() {
    let fx = Fixture::new("ecrt");
    arm_early(&fx);
    let team = fx.team(1);
    let res = fx.root_run(&Fixture::start_args("n1", &team));
    assert!(res.ok(), "{}", res.body);
    assert_first_connection(&fx, &team, "n1", "FIRST_CREATE");
}

#[test]
fn first_connection_works_for_a_seat_added_to_a_running_team() {
    let fx = Fixture::new("eadd");
    fx.start_level1();
    arm_early(&fx);
    let team = fx.team(1);
    let res = fx.root_run(&Fixture::start_args("n2", &team));
    assert!(res.ok(), "{}", res.body);
    assert_first_connection(&fx, &team, "n2", "FIRST_ADD");
}

#[test]
fn first_connection_works_after_one_seat_restarts() {
    let fx = Fixture::new("eone");
    fx.start_level1();
    arm_early(&fx);
    let team = fx.team(1);
    let before = fx.seat_pane(&team, "n1");
    let res = fx.root_run(&["restart", "n1", "--team", &team, "--json"]);
    assert!(res.ok(), "{}", res.body);
    fx.wait_seat(&team, "n1");
    assert_ne!(
        fx.seat_pane(&team, "n1"),
        before,
        "fixture: restart opens a new pane"
    );
    assert_first_connection(&fx, &team, "n1", "FIRST_RESTART");
}

#[test]
fn first_connection_works_for_every_seat_after_a_team_restart() {
    let fx = Fixture::new("eall");
    fx.start_level1();
    let team = fx.team(1);
    let added = fx.root_run(&Fixture::start_args("n2", &team));
    assert!(added.ok(), "{}", added.body);
    fx.wait_seat(&team, "n2");
    arm_early(&fx);
    let before = [fx.seat_pane(&team, "n1"), fx.seat_pane(&team, "n2")];
    let res = fx.root_run(&["team", "restart", "--team", &team, "--json"]);
    assert!(res.ok(), "{}", res.body);
    for (seat, old) in ["n1", "n2"].iter().zip(before) {
        fx.wait_seat(&team, seat);
        assert_ne!(
            fx.seat_pane(&team, seat),
            old,
            "fixture: {seat} was replaced"
        );
        assert_first_connection(&fx, &team, seat, &format!("FIRST_TEAM_RESTART_{seat}"));
    }
}

/// After the real window exists, the runtime directory refuses new files, so
/// the seat cannot be recorded: its provider must never start.
fn break_recording_after_spawn(fx: &Fixture) {
    let root = fx.root.display();
    std::fs::write(
        fx.root.join("stub/tmux"),
        format!(
            r#"#!/bin/sh
'{tmux}' "$@" || exit $?
[ -e '{root}/break-after-spawn' ] || exit 0
for arg do
    case "$arg" in new-window|new-session) rm -f '{root}/break-after-spawn'; chmod 0500 '{root}/.team/runtime'; exit 0;; esac
done
"#,
            tmux = fx.tmux.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        fx.root.join("stub/tmux"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(fx.root.join("break-after-spawn"), b"").unwrap();
}

fn provider_starts(fx: &Fixture) -> Vec<String> {
    let mut dumps: Vec<String> = std::fs::read_dir(fx.root.join("envdump"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".env"))
        .collect();
    dumps.sort();
    dumps
}

fn waiting_processes(fx: &Fixture) -> Vec<String> {
    let ps = Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
        .unwrap();
    let root = fx.root.display().to_string();
    // A tmux server keeps the command that created its first window as its title.
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter(|line| line.contains(&root) && line.contains("wait-for"))
        .filter(|line| !line.contains(" new-session ") && !line.contains(" new-window "))
        .map(str::to_owned)
        .collect()
}

fn assert_unrecorded_seat_left_nothing(
    fx: &Fixture,
    res: &Res,
    team: &str,
    seat: &str,
    panes: &[String],
    starts: &[String],
) {
    std::fs::set_permissions(
        fx.root.join(".team/runtime"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    assert!(
        !fx.root.join("break-after-spawn").exists(),
        "fixture: no window was opened"
    );
    assert!(
        !res.ok(),
        "a seat that could not be recorded was reported started: {}",
        res.body
    );
    assert_eq!(
        provider_starts(fx),
        starts,
        "the provider started although its seat was never recorded"
    );
    assert_eq!(fx.live_panes(), panes, "a pane outlived the failed start");
    assert!(
        waiting_processes(fx).is_empty(),
        "{:?}",
        waiting_processes(fx)
    );
    if fx.root.join(".team/runtime/state.json").exists() {
        assert_ne!(
            fx.row(team, seat)["status"],
            "running",
            "{}",
            fx.row(team, seat)
        );
    }
}

#[test]
fn a_new_team_seat_that_cannot_be_recorded_never_starts_and_leaves_nothing() {
    let fx = Fixture::new("abcr");
    fx.request("root", "true"); // the fixture's own root provider is up before the snapshot
    let (panes, starts) = (fx.live_panes(), provider_starts(&fx));
    break_recording_after_spawn(&fx);
    let team = fx.team(1);
    let res = fx.root_run(&Fixture::start_args("n1", &team));
    assert_unrecorded_seat_left_nothing(&fx, &res, &team, "n1", &panes, &starts);
}

#[test]
fn an_added_seat_that_cannot_be_recorded_never_starts_and_leaves_nothing() {
    let fx = Fixture::new("abad");
    fx.start_level1();
    let (panes, starts) = (fx.live_panes(), provider_starts(&fx));
    break_recording_after_spawn(&fx);
    let team = fx.team(1);
    let res = fx.root_run(&Fixture::start_args("n2", &team));
    assert_unrecorded_seat_left_nothing(&fx, &res, &team, "n2", &panes, &starts);
}

// ──────────── M32: a named send is refused only for the caller's own conflict ────────────
//
// Owner ruling 2026-12-19 (wiki `cli:commands/a-named-send-is-refused-only-when-its-target-
// cannot-receive-or-the-callers-own-record-conflicts`): terminal leftovers, a team session
// without a record, an unreadable cwd state and a leader's cwd team count never block a named
// send; only a record that IS the calling process and contradicts itself does.

/// The single inbox row of `agent` in `team` (workspace `ws`) whose content is `content`.
fn stored_row(ws: &Path, team: &str, agent: &str, content: &str) -> Value {
    let inbox = team_agent::inbox_store::read(ws, agent, 50, Some(team)).unwrap();
    let rows: Vec<Value> = inbox["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["content"] == content)
        .cloned()
        .collect();
    assert_eq!(rows.len(), 1, "{agent}@{team} must hold exactly one {content:?}: {inbox}");
    rows[0].clone()
}

fn assert_stored_from(res: &Res, ws: &Path, team: &str, agent: &str, content: &str, sender: &str) {
    assert!(
        res.code == Some(0) && res.json["ok"] == true && res.json["status"] == "stored",
        "named send must be stored, exit {:?}: {}",
        res.code,
        res.body
    );
    for lock in ["invalid_caller_tuple", "leader scope could not be verified"] {
        assert!(!res.body.contains(lock), "{lock}: {}", res.body);
    }
    let row = stored_row(ws, team, agent, content);
    assert_eq!(row["sender"], sender, "{row}");
    assert_eq!(row["message_id"], res.json["message_id"], "{row}");
}

/// `team-agent ARGS` from the test process: a caller outside every fixture terminal
/// and every team record, with the fixture HOME/PATH plus exactly `extra`.
fn outside_cli(fx: &Fixture, cwd: &Path, extra: &[(&str, &str)], args: &[&str]) -> Res {
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", &fx.home)
        .env(
            "PATH",
            format!(
                "{}:{}:/usr/bin:/bin",
                fx.root.join("stub").display(),
                fx.tmux.parent().unwrap().display()
            ),
        )
        .env("TMPDIR", &fx.root)
        .env("TMUX_TMPDIR", &fx.tmux_tmpdir)
        .envs(extra.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let body = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.code() != Some(101) && !body.contains("panicked at"), "CLI crashed: {body}");
    Res {
        code: out.status.code(),
        json: serde_json::from_str(&stdout).unwrap_or(Value::Null),
        body,
    }
}

/// Run `command` in a new window of `session` on `socket` (cwd `cwd`, fixture HOME/PATH).
/// The window's own shell stays alive afterwards as that pane's process.
fn run_in_new_window(fx: &Fixture, socket: &Path, session: &str, cwd: &Path, name: &str, command: &str) -> Res {
    let path = fx.root.join("envdump").join(format!("m32-{name}"));
    let script = path.with_extension("sh");
    std::fs::write(
        &script,
        format!(
            "export HOME='{home}' TMPDIR='{root}' TMUX_TMPDIR='{tt}' PATH='{bin}:{tmux}:/usr/bin:/bin'\ncd '{cwd}'\n{{ {command}; }} > {p}.out 2> {p}.err\necho $? > {p}.tmp\nmv {p}.tmp {p}.code\nexec sleep 600\n",
            home = fx.home.display(),
            root = fx.root.display(),
            tt = fx.tmux_tmpdir.display(),
            bin = fx.root.join("stub").display(),
            tmux = fx.tmux.parent().unwrap().display(),
            cwd = cwd.display(),
            p = path.display(),
        ),
    )
    .unwrap();
    let out = Command::new(&fx.tmux)
        .arg("-S")
        .arg(socket)
        .args(["new-window", "-d", "-t", &format!("{session}:"), "/bin/sh"])
        .arg(&script)
        .output()
        .unwrap();
    assert!(out.status.success(), "fixture: new window in {session}: {}", text(&out));
    await_result(&path, command)
}

/// A terminal inside `seat`'s own team-owned session that no team record belongs to.
fn run_in_team_session(fx: &Fixture, seat: &str, command: &str) -> Res {
    let env = fx.seat_env(seat);
    let socket = PathBuf::from(env["TMUX"].split(',').next().unwrap());
    let session = Command::new(&fx.tmux)
        .arg("-S")
        .arg(&socket)
        .args(["display-message", "-p", "-t", &env["TMUX_PANE"], "#{session_name}"])
        .output()
        .unwrap();
    let session = String::from_utf8(session.stdout).unwrap().trim().to_string();
    assert!(!session.is_empty(), "fixture: {seat}'s team session");
    run_in_new_window(fx, &socket, &session, &fx.root, &format!("window-{seat}"), command)
}

/// Workspace B beside the fixture root: a second user terminal (a plain shell on the
/// fixture's caller server) claims a leader team there. Returns B and that team key.
fn other_workspace_leader(fx: &Fixture) -> (PathBuf, String) {
    let ws = fx.root.join("wsb");
    std::fs::create_dir_all(&ws).unwrap();
    let ws = ws.canonicalize().unwrap();
    let claim = run_in_new_window(fx, &fx.caller_socket, "fixture-root-leader", &ws, "wsb-leader", "team-agent claim-leader --json");
    assert!(claim.ok(), "fixture: workspace B leader must claim a team: {}", claim.body);
    let state: Value = serde_json::from_slice(&std::fs::read(ws.join(".team/runtime/state.json")).unwrap()).unwrap();
    let teams: Vec<&String> = state["teams"].as_object().unwrap().keys().collect();
    assert_eq!(teams.len(), 1, "fixture: workspace B holds the claimed team only: {state}");
    (ws, teams[0].clone())
}

#[test]
fn m32_a1_unbound_caller_with_a_live_foreign_pane_sends_as_operator() {
    let fx = Fixture::new("m32a1");
    fx.start_level1();
    let env = fx.seat_env("n1");
    let res = outside_cli(
        &fx,
        &fx.root,
        &[("TMUX", &env["TMUX"]), ("TMUX_PANE", &env["TMUX_PANE"])],
        &["send", "n1", "m32-a1", "--mailbox", "--json", "--workspace", "."],
    );
    assert_stored_from(&res, &fx.root, &fx.team(1), "n1", "m32-a1", "operator");
}

#[test]
fn m32_a2_a_pane_variable_without_tmux_never_blocks_a_named_send() {
    let fx = Fixture::new("m32a2");
    fx.start_level1();
    let pane = fx.seat_pane(&fx.team(1), "n1");
    let res = outside_cli(
        &fx,
        &fx.root,
        &[("TMUX_PANE", &pane)],
        &["send", "n1", "m32-a2", "--mailbox", "--json", "--workspace", "."],
    );
    assert_stored_from(&res, &fx.root, &fx.team(1), "n1", "m32-a2", "operator");
}

#[test]
fn m32_a3_a_dead_tmux_server_in_the_environment_never_blocks_a_named_send() {
    let fx = Fixture::new("m32a3");
    fx.start_level1();
    let dead = format!("{},1,0", fx.root.join("dead.sock").display());
    let res = outside_cli(
        &fx,
        &fx.root,
        &[("TMUX", &dead), ("TMUX_PANE", "%0")],
        &["send", "n1", "m32-a3", "--mailbox", "--json", "--workspace", "."],
    );
    assert_stored_from(&res, &fx.root, &fx.team(1), "n1", "m32-a3", "operator");
}

#[test]
fn m32_a4_a_terminal_in_a_team_session_without_a_record_sends_as_operator() {
    let fx = Fixture::new("m32a4");
    fx.start_level1();
    let res = run_in_team_session(&fx, "n1", "team-agent send n1 m32-a4 --mailbox --json --workspace .");
    assert_stored_from(&res, &fx.root, &fx.team(1), "n1", "m32-a4", "operator");
}

#[test]
fn m32_a5_an_unreadable_cwd_state_never_blocks_an_explicit_target() {
    let fx = Fixture::new("m32a5");
    fx.start_level1();
    let cwd = fx.root.join("badcwd");
    std::fs::create_dir_all(cwd.join(".team/runtime")).unwrap();
    std::fs::write(cwd.join(".team/runtime/state.json"), b"{").unwrap();
    let team = fx.team(1);
    let root = fx.root.display().to_string();
    let res = outside_cli(
        &fx,
        &cwd,
        &[],
        &["send", "n1", "m32-a5", "--mailbox", "--json", "--workspace", &root, "--team", &team],
    );
    assert_stored_from(&res, &fx.root, &team, "n1", "m32-a5", "operator");
    // The unreadable workspace is now the target: the refusal names the target, not the caller.
    let own = outside_cli(&fx, &cwd, &[], &["send", "n1", "m32-a5-own", "--mailbox", "--json"]);
    assert_eq!(own.code, Some(1), "{}", own.body);
    assert!(!own.body.contains("invalid_caller_tuple"), "{}", own.body);
    assert!(!cwd.join(".team/inbox").exists(), "nothing may be stored in the unreadable workspace");
}

#[test]
fn m32_a7_a_worker_with_a_borrowed_pane_variable_sends_as_itself() {
    let fx = Fixture::new("m32a7");
    fx.chain(2);
    let borrowed = fx.seat_pane(&fx.team(1), "n1");
    let res = fx.request(
        "n2",
        &format!("export TMUX_PANE='{borrowed}'; team-agent send leader m32-a7 --mailbox --json --workspace ."),
    );
    assert!(res.ok(), "exit {:?}: {}", res.code, res.body);
    assert_sent_as(&fx, &fx.team(2), "n2", &res.json, "m32-a7");
}

/// Guard (green on base): the relaxation is send-only; start keeps its caller check.
#[test]
fn m32_a8_the_same_unbound_caller_still_cannot_start_from_a_borrowed_pane() {
    let fx = Fixture::new("m32a8");
    fx.start_level1();
    let env = fx.seat_env("n1");
    let ghost = format!("tnd{}ghost", fx.tag);
    let res = outside_cli(
        &fx,
        &fx.root,
        &[("TMUX", &env["TMUX"]), ("TMUX_PANE", &env["TMUX_PANE"])],
        &["start", "ghost", "--team", &ghost, "--provider", "claude", "--model", MODEL, "--bypass", "true", "--json", "--workspace", "."],
    );
    assert!(res.code != Some(0) && res.body.contains("invalid_caller_tuple"), "{}", res.body);
    assert!(fx.team_node(&ghost).is_null(), "refusal must not write teams.{ghost}");
}

/// The root leader leads two teams in its cwd and has no launched team: an explicit
/// target in another workspace is reached by flags and by the qualified address that
/// `team-agent leaders` prints (M32 lock C5).
#[test]
fn m32_b1_b2_a_multi_team_leader_reaches_another_workspaces_leader() {
    let fx = Fixture::new("m32b1");
    fx.start_level1();
    let second = format!("tnd{}l1b", fx.tag);
    assert!(fx.root_run(&Fixture::start_args("m1", &second)).ok(), "fixture: second team");
    fx.wait_seat(&second, "m1");
    let (ws, tb) = other_workspace_leader(&fx);
    let b1 = fx.request(
        "root",
        &format!("team-agent send leader m32-b1 --mailbox --json --workspace '{}' --team {tb}", ws.display()),
    );
    assert_stored_from(&b1, &ws, &tb, "leader", "m32-b1", "operator");
    let b2 = fx.request(
        "root",
        &format!("team-agent send '{}::{tb}/leader' m32-b2 --mailbox --json", ws.display()),
    );
    assert_stored_from(&b2, &ws, &tb, "leader", "m32-b2", "operator");
}

/// Same leader: an unscoped name present in both of its teams is a target ambiguity
/// (`name_ambiguous` with both candidates), never a caller-scope refusal; selecting one of
/// its own teams keeps the leader signature and that team.
#[test]
fn m32_b5_b6_a_multi_team_leaders_unscoped_name_is_a_target_ambiguity() {
    let fx = Fixture::new("m32b5");
    fx.start_level1();
    let first = fx.team(1);
    let second = format!("tnd{}l1b", fx.tag);
    assert!(fx.root_run(&Fixture::start_args("n1", &second)).ok(), "fixture: same-name seat in a second team");
    fx.wait_seat(&second, "n1");
    let ambiguous = fx.request("root", "team-agent send n1 m32-b5 --mailbox --json --workspace .");
    assert_eq!(ambiguous.code, Some(1), "{}", ambiguous.body);
    assert!(ambiguous.body.contains("name_ambiguous"), "{}", ambiguous.body);
    assert!(ambiguous.body.contains(&first) && ambiguous.body.contains(&second), "{}", ambiguous.body);
    assert!(!ambiguous.body.contains("leader scope could not be verified"), "{}", ambiguous.body);
    assert!(!all_inbox_contains(&fx.root, "m32-b5"), "nothing may be stored");
    let own = fx.request("root", &format!("team-agent send n1 m32-b6 --mailbox --json --team {first} --workspace ."));
    assert!(own.ok(), "{}", own.body);
    let row = stored_row(&fx.root, &first, "n1", "m32-b6");
    assert_ne!(row["sender"], "operator", "a selected own team keeps the leader signature: {row}");
}

/// The root leader's only team is stopped while it stays the recorded owner (retained).
/// A cross-workspace send already re-resolves against the target; the same-workspace send
/// to that team's kept member was refused with the leader-scope lock (M32 lock C6).
#[test]
fn m32_b4_a_leader_whose_team_stopped_still_sends_in_its_own_workspace() {
    let fx = Fixture::new("m32b4");
    fx.start_level1();
    let team = fx.team(1);
    let (ws, tb) = other_workspace_leader(&fx);
    let receiver = fx.team_node(&team)["leader_receiver"].clone();
    assert!(receiver["pane_pid"].is_number(), "fixture: the root terminal's receiver record: {receiver}");
    let stop = fx.root_run(&["stop", "--team", &team, "--json"]);
    assert!(stop.ok(), "fixture: stop the root leader's team: {}", stop.body);
    // The retained shape the caller resolver knows: a shutdown team without a receiver whose
    // owner record is still this terminal's lifetime.
    let mut state = fx.state();
    state["teams"][&team]["status"] = "shutdown".into();
    state["teams"][&team]["team_owner"] = receiver;
    state["teams"][&team]["leader_receiver"] = Value::Null;
    save_state(&fx, &state);
    let other = fx.request(
        "root",
        &format!("team-agent send leader m32-b4-other --mailbox --json --workspace '{}' --team {tb}", ws.display()),
    );
    assert_stored_from(&other, &ws, &tb, "leader", "m32-b4-other", "operator");
    let own = fx.request("root", &format!("team-agent send n1 m32-b4 --mailbox --json --team {team} --workspace ."));
    assert_stored_from(&own, &fx.root, &team, "n1", "m32-b4", "operator");
}

fn all_inbox_contains(ws: &Path, needle: &str) -> bool {
    let mut stack = vec![ws.join(".team/inbox")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if std::fs::read_to_string(&path).is_ok_and(|text| text.contains(needle)) {
                return true;
            }
        }
    }
    false
}

// ──────────── TA-1: a sub-team in another workspace (Issue #674) ────────────
//
// Workspace one holds team A with members ta1m (pane P) and ta1p. From P, ta1m starts team B
// with worker ta1b1 in workspace two. Which identity signs is decided by the selected team's
// own current binding, never by the calling directory or by the pane number alone.

const TA1_M: &str = "ta1m";
const TA1_P: &str = "ta1p";
const TA1_B1: &str = "ta1b1";

struct SubTeam {
    fx: Fixture,
    ws: PathBuf,
    a: String,
    b: String,
    /// Pane of ta1m, the member that leads B.
    m: String,
    /// Pane of ta1p, a member of A that leads nothing.
    p: String,
}

fn read_state(ws: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(ws.join(".team/runtime/state.json")).unwrap()).unwrap()
}

/// Every file below the workspace's inbox with its exact bytes.
fn inbox_bytes(ws: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![ws.join(".team/inbox")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

impl SubTeam {
    fn new(label: &str) -> Self {
        let fx = Fixture::new(label);
        let a = fx.team(1);
        let b = format!("tnd{}sub", fx.tag);
        for seat in [TA1_M, TA1_P] {
            let res = fx.root_run(&Fixture::start_args(seat, &a));
            assert!(res.ok(), "fixture: root starts {seat} in {a}: {}", res.body);
            fx.wait_seat(&a, seat);
        }
        let ws = fx.root.join("wsb");
        std::fs::create_dir_all(&ws).unwrap();
        let (m, p) = (fx.seat_pane(&a, TA1_M), fx.seat_pane(&a, TA1_P));
        let sub = Self { fx, ws, a, b, m, p };
        let a_before = sub.fx.team_node(&sub.a);
        let start = sub.run(&sub.m, &format!(
            "team-agent start {TA1_B1} --workspace '{}' --team {} --provider claude --model {MODEL} --bypass true --json",
            sub.ws.display(), sub.b
        ));
        assert!(start.ok(), "fixture: {TA1_M} starts {} in workspace two: {}", sub.b, start.body);
        assert_eq!(start.json["steps"][0]["leader_bind_ok"], true, "{}", start.body);
        sub.wait_b1();
        for role in ["team_owner", "leader_receiver"] {
            assert_eq!(sub.b_node()[role]["pane_id"], sub.m.as_str(), "{role} of B is P: {}", sub.b_node());
            assert_eq!(sub.fx.team_node(&sub.a)[role], a_before[role], "starting B leaves A's {role} alone");
        }
        // Every inbox comparison starts from a B inbox that exists and holds one record.
        let seed = outside_cli(&sub.fx, &sub.ws, &[], &[
            "send", TA1_B1, "ta1-seed", "--mailbox", "--json", "--workspace", ".", "--team", &sub.b,
        ]);
        assert!(seed.ok(), "fixture: operator seeds B's inbox: {}", seed.body);
        assert!(all_inbox_contains(&sub.ws, "ta1-seed"), "fixture: inbox location");
        sub
    }

    fn b_node(&self) -> Value {
        read_state(&self.ws)["teams"][&self.b].clone()
    }

    fn b_binding(&self) -> (Value, Value) {
        let node = self.b_node();
        (node["team_owner"].clone(), node["leader_receiver"].clone())
    }

    fn b1_env(&self) -> PathBuf {
        let pane = self.b_node()["agents"][TA1_B1]["pane_id"].as_str().unwrap_or("none").to_string();
        self.fx.root.join("envdump").join(format!("wsb{pane}.env"))
    }

    fn wait_b1(&self) {
        let deadline = Instant::now() + Duration::from_secs(25);
        while self.b_node()["agents"][TA1_B1]["status"] != "running" || !self.b1_env().exists() {
            assert!(Instant::now() < deadline, "fixture: {TA1_B1} never ran: {}", self.b_node());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// What ta1b1's terminal shows, to prove that a refusal typed nothing.
    fn b1_screen(&self) -> String {
        let env = std::fs::read(self.b1_env()).unwrap();
        let env = String::from_utf8_lossy(&env);
        let value = |key: &str| env.split('\0').find_map(|kv| kv.strip_prefix(key)).unwrap().to_string();
        let out = Command::new(&self.fx.tmux)
            .args(["-S", value("TMUX=").split(',').next().unwrap(), "capture-pane", "-p", "-t", &value("TMUX_PANE=")])
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture: capture {TA1_B1}: {}", text(&out));
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn run(&self, pane: &str, command: &str) -> Res {
        self.fx.pane_request(pane, command)
    }

    fn to_b(&self) -> String {
        format!("--workspace '{}' --team {}", self.ws.display(), self.b)
    }

    fn send_b(&self, pane: &str, to: &str, content: &str) -> Res {
        self.run(pane, &format!("team-agent send {to} {content} {} --json", self.to_b()))
    }

    fn send_a(&self, pane: &str, to: &str, content: &str) -> Res {
        self.run(pane, &format!("team-agent send {to} {content} --workspace '{}' --team {} --json", self.fx.root.display(), self.a))
    }

    fn doctor_b(&self, pane: &str) -> Res {
        self.run(pane, &format!("team-agent doctor {} --json", self.to_b()))
    }

    /// Delivered to B once, signed by `member` of A with its full address: never B's leader,
    /// never an anonymous operator.
    fn assert_in_b_from_member(&self, res: &Res, member: &str, to: &str, content: &str) {
        assert!(res.ok(), "{member} names B and must reach {to}, exit {:?}: {}", res.code, res.body);
        assert!(!res.body.contains("peer_not_in_scope"), "{}", res.body);
        let row = stored_row(&self.ws, &self.b, to, content);
        assert_eq!(row["sender"], self.member_address(member), "signed as the member: {row}");
        assert_eq!(row["origin_workspace"], self.fx.root.to_str().unwrap(), "{row}");
        assert_eq!(row["origin_team"], self.a.as_str(), "{row}");
        assert_eq!(row["message_id"], res.json["message_id"], "{row}");
    }

    fn member_address(&self, member: &str) -> String {
        format!("{}::{}/{member}", self.fx.root.display(), self.a)
    }

    /// A typed refusal caused by the target: exit 1, nothing stored or typed in B.
    fn assert_target_refused(&self, res: &Res, before: &BTreeMap<PathBuf, Vec<u8>>, screen: &str) {
        assert_eq!(res.code, Some(1), "a target that cannot be resolved exits 1: {}", res.body);
        assert_eq!(res.json["status"], "refused", "{}", res.body);
        assert_eq!(res.json["stored"], false, "{}", res.body);
        assert!(!res.body.contains("peer_not_in_scope"), "the reason is the target's own: {}", res.body);
        assert!(!res.body.contains("usage error"), "{}", res.body);
        assert_eq!(&inbox_bytes(&self.ws), before, "a refusal leaves every inbox of workspace two byte-identical");
        assert_eq!(self.b1_screen(), screen, "a refusal types nothing into {TA1_B1}");
    }

    /// Change B's stored record in place.
    fn edit_b(&self, change: impl FnOnce(&mut Value)) {
        let mut state = read_state(&self.ws);
        change(&mut state["teams"][&self.b]);
        std::fs::write(self.ws.join(".team/runtime/state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    }

    /// Mailbox send to B, so a signature is checked without waiting for a terminal.
    fn mail_b(&self, pane: &str, content: &str) -> Res {
        self.run(pane, &format!("team-agent send {TA1_B1} {content} --mailbox {} --json", self.to_b()))
    }

    /// Stored exactly once in B, under B's leader.
    fn assert_as_b_leader(&self, res: &Res, to: &str, content: &str) {
        assert!(res.ok(), "B's leader must reach {to}, exit {:?}: {}", res.code, res.body);
        let row = stored_row(&self.ws, &self.b, to, content);
        assert_eq!(row["sender"], "leader", "signed as B's leader: {row}");
        assert_eq!(row["message_id"], res.json["message_id"], "{row}");
    }

    fn assert_as_member(&self, res: &Res, sender: &str, to: &str, content: &str) {
        assert!(res.ok(), "{sender} must reach {to} in its own team, exit {:?}: {}", res.code, res.body);
        let row = stored_row(&self.fx.root, &self.a, to, content);
        assert_eq!(row["sender"], sender, "signed as the member: {row}");
    }

    /// End ta1m's process and let a new provider process take over the same pane number.
    /// Returns the new pid; no team record is changed.
    fn replace_process_in_p(&self) -> u32 {
        let old = self.fx.row(&self.a, TA1_M)["pane_pid"].as_u64().unwrap();
        let dump = self.fx.root.join("envdump").join(format!("{}.env", self.m));
        let env = std::fs::read(&dump).unwrap();
        let env = String::from_utf8_lossy(&env);
        let socket = env.split('\0').find_map(|kv| kv.strip_prefix("TMUX=")).unwrap().split(',').next().unwrap().to_string();
        std::fs::remove_file(&dump).unwrap();
        let mut command = Command::new(&self.fx.tmux);
        command.args(["-S", &socket, "respawn-pane", "-k", "-t", &self.m, "-c"]).arg(&self.fx.root);
        for key in ["HOME", "PATH", "TMPDIR", "TMUX_TMPDIR"] {
            let value = env.split('\0').find_map(|kv| kv.strip_prefix(&format!("{key}="))).unwrap_or_else(|| panic!("fixture: {key} in {env}"));
            command.arg("-e").arg(format!("{key}={value}"));
            // tmux takes PATH from the requesting client, not from -e.
            command.env(key, value);
        }
        let out = command.arg(format!("exec '{}'", self.fx.root.join("stub/claude").display())).output().unwrap();
        assert!(out.status.success(), "fixture: respawn P: {}", text(&out));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !dump.exists() {
            assert!(Instant::now() < deadline, "fixture: the new process in P never started");
            std::thread::sleep(Duration::from_millis(100));
        }
        let out = Command::new(&self.fx.tmux)
            .args(["-S", &socket, "display-message", "-p", "-t", &self.m, "#{pane_pid}"])
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert_ne!(u64::from(pid), old, "fixture: P must hold a different process");
        pid
    }
}

fn link(res: &Res, id: &str) -> Value {
    res.json["links"]
        .as_array()
        .and_then(|links| links.iter().find(|link| link["id"] == id))
        .unwrap_or_else(|| panic!("doctor reports no {id}: {}", res.body))
        .clone()
}

/// Acceptance 1: the member that leads B reaches B's worker and B's leader as B's leader,
/// from any directory, and sending rewrites no binding.
#[test]
fn ta1_1_a_member_sends_to_the_team_it_leads_in_another_workspace_as_its_leader() {
    let sub = SubTeam::new("ta1a");
    let binding = sub.b_binding();
    let worker = sub.send_b(&sub.m, TA1_B1, "ta1-one-worker");
    sub.assert_as_b_leader(&worker, TA1_B1, "ta1-one-worker");
    let leader = sub.send_b(&sub.m, "leader", "ta1-one-leader");
    sub.assert_as_b_leader(&leader, "leader", "ta1-one-leader");
    let inside = sub.run(&sub.m, &format!(
        "cd '{}' && team-agent send {TA1_B1} ta1-one-cwd --mailbox {} --json", sub.ws.display(), sub.to_b()
    ));
    sub.assert_as_b_leader(&inside, TA1_B1, "ta1-one-cwd");
    assert_eq!(sub.b_binding(), binding, "a send never claims or rewrites B");
}

/// Acceptance 2: leading B changes nothing about sends to A. A team that ta1m neither leads nor
/// belongs to is reachable by name, under ta1m's own signature.
#[test]
fn ta1_2_the_same_pane_still_sends_to_its_own_team_as_the_member() {
    let sub = SubTeam::new("ta1b");
    for to in ["leader", TA1_P] {
        let content = format!("ta1-two-{to}");
        let res = sub.send_a(&sub.m, to, &content);
        sub.assert_as_member(&res, TA1_M, to, &content);
    }
    let other = format!("tnd{}other", sub.fx.tag);
    let started = sub.fx.root_run(&Fixture::start_args("ta1c1", &other));
    assert!(started.ok(), "fixture: root starts a second team: {}", started.body);
    sub.fx.wait_seat(&other, "ta1c1");
    let owner = sub.fx.team_node(&other)["team_owner"].clone();
    let res = sub.run(&sub.m, &format!("team-agent send ta1c1 ta1-two-other --mailbox --workspace . --team {other} --json"));
    assert!(res.ok(), "a named sibling team is reachable, exit {:?}: {}", res.code, res.body);
    let row = stored_row(&sub.fx.root, &other, "ta1c1", "ta1-two-other");
    assert_eq!(row["sender"], sub.member_address(TA1_M), "{row}");
    assert_eq!(sub.fx.team_node(&other)["team_owner"], owner, "a send takes nothing over");
}

/// Acceptance 3: a member of A that does not lead B reaches it by --team and by qualified
/// address, in JSON and for a human reader. A bare name still stays inside its own team.
#[test]
fn ta1_3_a_member_reaches_a_team_it_names_under_its_own_signature() {
    let sub = SubTeam::new("ta1c");
    let binding = sub.b_binding();
    let named = sub.send_b(&sub.p, TA1_B1, "ta1-three");
    sub.assert_in_b_from_member(&named, TA1_P, TA1_B1, "ta1-three");
    let qualified = sub.run(&sub.p, &format!("team-agent send '{}::{}/leader' ta1-three-q --json", sub.ws.display(), sub.b));
    sub.assert_in_b_from_member(&qualified, TA1_P, "leader", "ta1-three-q");
    let human = sub.run(&sub.p, &format!("team-agent send {TA1_B1} ta1-three-h {}", sub.to_b()));
    assert_eq!(human.code, Some(0), "{}", human.body);
    let row = stored_row(&sub.ws, &sub.b, TA1_B1, "ta1-three-h");
    assert_eq!(row["sender"], sub.member_address(TA1_P), "{row}");
    assert_eq!(sub.b_binding(), binding, "a member's send never claims or rewrites B");

    let before = (inbox_bytes(&sub.fx.root), inbox_bytes(&sub.ws));
    let bare = sub.run(&sub.p, &format!("team-agent send {TA1_B1} ta1-three-bare --json"));
    assert_eq!(bare.code, Some(1), "{}", bare.body);
    assert_eq!(bare.json["reason"], "name_not_resolvable", "{}", bare.body);
    assert!(!bare.body.contains(&sub.b), "a bare name is looked up in the sender's team only: {}", bare.body);
    assert_eq!((inbox_bytes(&sub.fx.root), inbox_bytes(&sub.ws)), before, "a bare name reaches no other team");
}

/// A host leader alias is looked up for a member like for anyone else; only an unknown name is
/// refused.
#[test]
fn ta1_3_a_leader_alias_works_for_a_member_and_an_unknown_one_is_refused() {
    let sub = SubTeam::new("ta1j");
    let registry = sub.fx.home.join(".team-agent/leaders");
    let entry: Value = std::fs::read_dir(&registry)
        .unwrap_or_else(|error| panic!("fixture: {}: {error}", registry.display()))
        .flatten()
        .filter_map(|file| serde_json::from_slice(&std::fs::read(file.path()).ok()?).ok())
        .find(|entry: &Value| entry["team_key"] == sub.b.as_str())
        .expect("fixture: B's leader is registered");
    let alias = entry["qualified_name"].as_str().unwrap();
    let member = sub.run(&sub.p, &format!("team-agent send --to-leader '{alias}' ta1-alias --json"));
    sub.assert_in_b_from_member(&member, TA1_P, "leader", "ta1-alias");
    let leads = sub.run(&sub.m, &format!("team-agent send --to-leader '{alias}' ta1-alias-own --json"));
    sub.assert_as_b_leader(&leads, "leader", "ta1-alias-own");

    let before = inbox_bytes(&sub.ws);
    let unknown = sub.run(&sub.p, &format!("team-agent send --to-leader '{alias}-absent' ta1-alias-absent --json"));
    assert_ne!(unknown.code, Some(0), "{}", unknown.body);
    assert!(unknown.body.contains("leader name is unknown or ambiguous"), "{}", unknown.body);
    assert_eq!(inbox_bytes(&sub.ws), before, "an unknown alias stores nothing");
}

/// One send to the parent team and the sub-team signs each recipient separately, in either
/// order. One bad address still stops all of it.
#[test]
fn ta1_3_one_send_to_the_parent_team_and_the_sub_team_signs_each_recipient() {
    let sub = SubTeam::new("ta1k");
    let parent = format!("{}::{}/{TA1_P}", sub.fx.root.display(), sub.a);
    let child = format!("{}::{}/{TA1_B1}", sub.ws.display(), sub.b);
    for (content, targets) in [("ta1-mixed-pc", format!("{parent},{child}")), ("ta1-mixed-cp", format!("{child},{parent}"))] {
        let res = sub.run(&sub.m, &format!("team-agent send --targets '{targets}' {content} --mailbox --json"));
        assert!(res.ok(), "{targets}, exit {:?}: {}", res.code, res.body);
        assert_eq!(stored_row(&sub.fx.root, &sub.a, TA1_P, content)["sender"], TA1_M, "{targets}: A sees its member");
        assert_eq!(stored_row(&sub.ws, &sub.b, TA1_B1, content)["sender"], "leader", "{targets}: B sees its leader");
    }

    let before = (inbox_bytes(&sub.fx.root), inbox_bytes(&sub.ws));
    let screen = sub.b1_screen();
    let absent = format!("{}::{}/ta1b2", sub.ws.display(), sub.b);
    for targets in [format!("{parent},{absent}"), format!("{absent},{parent}")] {
        let res = sub.run(&sub.m, &format!("team-agent send --targets '{targets}' ta1-mixed-bad --json"));
        sub.assert_target_refused(&res, &before.1, &screen);
        assert_eq!(res.json["reason"], "name_not_resolvable", "{targets}: {}", res.body);
        assert_eq!(inbox_bytes(&sub.fx.root), before.0, "{targets}: the good address got nothing either");
    }
}

/// A target that cannot be resolved is refused for its own reason. A member gets exactly the
/// answer an unbound operator gets, candidates included.
#[test]
fn ta1_3_an_unresolvable_target_gets_the_same_answer_for_a_member_and_an_operator() {
    let sub = SubTeam::new("ta1d");
    let before = inbox_bytes(&sub.ws);
    let screen = sub.b1_screen();
    let ws = sub.ws.display().to_string();
    let same = |to: &str, team: &str| {
        let member = sub.run(&sub.p, &format!("team-agent send {to} ta1-bad --workspace '{ws}' --team {team} --json"));
        let operator = outside_cli(&sub.fx, &sub.fx.root, &[], &["send", to, "ta1-bad", "--workspace", &ws, "--team", team, "--json"]);
        assert_eq!(operator.code, Some(1), "fixture: the operator is refused: {}", operator.body);
        assert_eq!(member.code, operator.code, "{}", member.body);
        for key in ["ok", "status", "reason", "error", "action", "stored", "candidates", "available_team_keys"] {
            assert_eq!(member.json[key], operator.json[key], "{key}: member {} operator {}", member.body, operator.body);
        }
        member
    };
    let typo = same("ta1b2", &sub.b);
    sub.assert_target_refused(&typo, &before, &screen);
    assert_eq!(typo.json["reason"], "name_not_resolvable", "{}", typo.body);
    assert!(typo.json["candidates"].to_string().contains(TA1_B1), "the target team's own candidates: {}", typo.body);
    let absent = same(TA1_B1, &format!("{}x", sub.b));
    sub.assert_target_refused(&absent, &before, &screen);
    assert!(absent.json["available_team_keys"].to_string().contains(&sub.b), "the teams that do exist there: {}", absent.body);
}

/// Acceptance 4: after another pane claims B, the old pane still reaches B, but as a plain member.
#[test]
fn ta1_4_the_old_pane_signs_as_a_member_after_another_pane_claims_the_team() {
    let sub = SubTeam::new("ta1e");
    let claim = run_in_new_window(&sub.fx, &sub.fx.caller_socket, "fixture-root-leader", &sub.ws, "ta1-claim",
        &format!("team-agent claim-leader {} --confirm --json", sub.to_b()));
    assert!(claim.ok(), "fixture: Q claims B: {}", claim.body);
    let binding = sub.b_binding();
    assert!(binding.0["pane_id"].is_string() && binding.0["pane_pid"] != sub.fx.row(&sub.a, TA1_M)["pane_pid"],
        "fixture: B's owner moved to Q: {}", sub.b_node());
    let sent = sub.send_b(&sub.m, TA1_B1, "ta1-four");
    sub.assert_in_b_from_member(&sent, TA1_M, TA1_B1, "ta1-four");
    let doctor = sub.doctor_b(&sub.m);
    assert_eq!(link(&doctor, "L5")["status"], "PASS", "doctor agrees with the send: {}", doctor.body);
    assert_eq!(sub.b_binding(), binding, "a send never takes B back");
    let own = sub.send_a(&sub.m, TA1_P, "ta1-four-own");
    sub.assert_as_member(&own, TA1_M, TA1_P, "ta1-four-own");
}

/// Acceptance 5: B's binding still names P, but the process in P is now ta1p. The pane number
/// alone confers nothing.
#[test]
fn ta1_5_a_reused_pane_number_does_not_inherit_the_leadership() {
    let sub = SubTeam::new("ta1f");
    let binding = sub.b_binding();
    let pid = sub.replace_process_in_p();
    let mut state = sub.fx.state();
    let agents = &mut state["teams"][&sub.a]["agents"];
    let old = agents[TA1_M].clone();
    let member = &mut agents[TA1_P];
    for key in ["pane_id", "tmux_socket", "tmux_endpoint", "window", "window_name", "session_name"] {
        if let Some(value) = old.get(key) {
            member[key] = value.clone();
        }
    }
    member["pane_pid"] = pid.into();
    member["pane_birth_identity"] = team_agent_contract::host::process::process_birth_identity(pid).unwrap().into();
    agents[TA1_M]["status"] = "stopped".into();
    save_state(&sub.fx, &state);
    let own = sub.send_a(&sub.m, "leader", "ta1-five-own");
    sub.assert_as_member(&own, TA1_P, "leader", "ta1-five-own");

    let sent = sub.send_b(&sub.m, TA1_B1, "ta1-five");
    sub.assert_in_b_from_member(&sent, TA1_P, TA1_B1, "ta1-five");
    assert_eq!(sub.b_binding(), binding, "B's old binding is left as it was");
}

/// Acceptance 5, control: a new process in P that no team record claims is an operator,
/// never B's leader.
#[test]
fn ta1_5_a_reused_pane_number_without_any_record_sends_as_operator() {
    let sub = SubTeam::new("ta1g");
    sub.replace_process_in_p();
    let res = sub.run(&sub.m, &format!("team-agent send {TA1_B1} ta1-five-op --mailbox {} --json", sub.to_b()));
    assert_stored_from(&res, &sub.ws, &sub.b, TA1_B1, "ta1-five-op", "operator");
}

/// Acceptance 6: doctor L5 says what a send would say, for the leader and for the other member,
/// and neither stores nor types anything.
#[test]
fn ta1_6_doctor_dispatch_agrees_with_send_for_both_callers() {
    let sub = SubTeam::new("ta1h");
    let before = inbox_bytes(&sub.ws);
    let screen = sub.b1_screen();
    let leads = sub.doctor_b(&sub.m);
    let stranger = sub.doctor_b(&sub.p);
    assert_eq!(inbox_bytes(&sub.ws), before, "doctor stores nothing");
    assert_eq!(sub.b1_screen(), screen, "doctor types nothing");

    for (caller, report) in [(TA1_M, &leads), (TA1_P, &stranger)] {
        assert_eq!(link(report, "L5")["status"], "PASS", "{caller} may send: {}", report.body);
        assert!(!report.body.contains("peer_not_in_scope"), "{}", report.body);
    }

    let sent = sub.mail_b(&sub.m, "ta1-six");
    sub.assert_as_b_leader(&sent, TA1_B1, "ta1-six");
    let sent = sub.mail_b(&sub.p, "ta1-six-p");
    sub.assert_in_b_from_member(&sent, TA1_P, TA1_B1, "ta1-six-p");

    // Ruling (a): a failed earlier link still blocks L5, whoever asks.
    let pid = sub.b_node()["agents"][TA1_B1]["pane_pid"].as_u64().unwrap();
    assert!(Command::new("/bin/kill").args(["-KILL", &pid.to_string()]).status().unwrap().success());
    std::thread::sleep(Duration::from_secs(1));
    let blocked = sub.doctor_b(&sub.p);
    assert_eq!(link(&blocked, "L5")["status"], "BLOCKED", "{}", blocked.body);
}

/// Acceptance 7: the command that leaders prints for B works from P with only the message
/// replaced.
#[test]
fn ta1_7_the_address_printed_by_leaders_works_from_the_leading_pane() {
    let sub = SubTeam::new("ta1i");
    let listed = sub.run(&sub.m, &format!("team-agent leaders --workspace '{}' --json", sub.ws.display()));
    assert_eq!(listed.code, Some(0), "{}", listed.body);
    let row = listed.json["leaders"].as_array().into_iter().flatten()
        .find(|row| row["team_key"] == sub.b.as_str())
        .unwrap_or_else(|| panic!("leaders must list B: {}", listed.body));
    let hint = row["send_hint"].as_str().unwrap();
    let at = hint.rfind("message").unwrap_or_else(|| panic!("the hint ends in a message placeholder: {hint}"));
    let command = format!("{}ta1-seven{}", &hint[..at], &hint[at + "message".len()..]);
    let res = sub.run(&sub.m, &command);
    assert_eq!(res.code, Some(0), "{command}: {}", res.body);
    let stored = stored_row(&sub.ws, &sub.b, "leader", "ta1-seven");
    assert_eq!(stored["sender"], "leader", "signed as B's leader: {stored}");
}

/// A stopped sub-team still takes mail from both callers. Its retained owner record keeps
/// proving who leads it.
#[test]
fn m50_a_stopped_sub_team_stores_mail_signed_by_its_retained_owner() {
    let sub = SubTeam::new("m50s");
    let receiver = sub.b_binding().1;
    let stop = sub.run(&sub.m, &format!("team-agent stop {} --json", sub.to_b()));
    assert!(stop.ok(), "fixture: B's leader stops B: {}", stop.body);
    let member = sub.mail_b(&sub.p, "m50-stop-p");
    sub.assert_in_b_from_member(&member, TA1_P, TA1_B1, "m50-stop-p");
    let leader = sub.mail_b(&sub.m, "m50-stop-m");
    sub.assert_as_b_leader(&leader, TA1_B1, "m50-stop-m");

    // The retained shape: no receiver any more, only the owner record of P's lifetime.
    for status in ["shutdown", "stopped"] {
        sub.edit_b(|b| {
            b["status"] = status.into();
            b["team_owner"] = receiver.clone();
            b["leader_receiver"] = Value::Null;
        });
        let content = format!("m50-retained-{status}");
        let leader = sub.mail_b(&sub.m, &content);
        sub.assert_as_b_leader(&leader, TA1_B1, &content);
        let content = format!("m50-retained-{status}-p");
        let member = sub.mail_b(&sub.p, &content);
        sub.assert_in_b_from_member(&member, TA1_P, TA1_B1, &content);
    }
    assert!(sub.b_binding().1.is_null(), "a send does not bind a receiver again");
}

/// A binding written before pane_birth_identity existed, on either side or on both, still proves
/// its leader. A recorded value that is wrong, or a missing pid, proves nothing: the member signs.
#[test]
fn m50_an_old_binding_without_a_birth_identity_still_signs_as_leader() {
    let sub = SubTeam::new("m50o");
    let (owner, receiver) = sub.b_binding();
    assert!(receiver["pane_birth_identity"].is_string() && receiver["pane_pid"].is_number(), "fixture: {receiver}");
    let without = |record: &Value, field: &str| {
        let mut record = record.clone();
        record.as_object_mut().unwrap().remove(field);
        record
    };
    let birth = "pane_birth_identity";
    let mut full = owner.clone();
    full[birth] = receiver[birth].clone();
    let mut other = receiver.clone();
    other[birth] = "another-lifetime".into();
    for (case, owner, receiver, leads) in [
        ("both", without(&owner, birth), without(&receiver, birth), true),
        ("receiver", full.clone(), without(&receiver, birth), true),
        ("owner", without(&owner, birth), receiver.clone(), true),
        ("wrong", without(&owner, birth), other, false),
        ("pidless", without(&owner, "pane_pid"), without(&receiver, "pane_pid"), false),
    ] {
        sub.edit_b(|b| {
            b["team_owner"] = owner.clone();
            b["leader_receiver"] = receiver.clone();
        });
        let content = format!("m50-old-{case}");
        let sent = sub.mail_b(&sub.m, &content);
        if leads {
            sub.assert_as_b_leader(&sent, TA1_B1, &content);
        } else {
            sub.assert_in_b_from_member(&sent, TA1_M, TA1_B1, &content);
        }
        assert_eq!(sub.b_binding(), (owner, receiver), "{case}: a send rewrites no binding");
    }
}
