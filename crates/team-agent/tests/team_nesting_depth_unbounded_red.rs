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
  for p in $(/bin/ps -axww -o pid=,command= | /usr/bin/awk 'index($0 " ", ENVIRON["M"] " ") {print $1}'); do kill -KILL "$p" 2>/dev/null; done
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
if [ "$1" = "--fixture-root" ]; then id=root; fi
/usr/bin/perl -e 'open(my $f, ">", $ARGV[0]) or exit 0; for my $k (sort keys %ENV) {{ print $f "$k=$ENV{{$k}}\0" }} close $f; rename $ARGV[0], $ARGV[1]' "{dump}/$id.env.tmp.$$" "{dump}/$id.env"
printf 'Claude Code\n> '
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
        let deadline = Instant::now() + Duration::from_secs(90);
        while !code.exists() {
            assert!(
                Instant::now() < deadline,
                "no response: {} {command}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let code = std::fs::read_to_string(code)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let stdout = std::fs::read_to_string(path.with_extension("out")).unwrap();
        let body = format!(
            "{stdout}{}",
            std::fs::read_to_string(path.with_extension("err")).unwrap()
        );
        assert!(
            code != 101 && !body.contains("panicked at"),
            "CLI crashed: {body}"
        );
        Res {
            code: Some(code),
            json: serde_json::from_str(&stdout).unwrap_or(Value::Null),
            body,
        }
    }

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
    assert_unbound_refusal(&reason, "caller conflicts with a team record");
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

#[test]
fn reused_pane_cannot_be_borrowed_by_an_unrelated_terminal() {
    let fx = Fixture::new("borrow");
    fx.start_level1();
    let env = fx.seat_env("n1");
    let prefix = format!(
        "export TMUX='{}' TMUX_PANE='{}'; ",
        env["TMUX"], env["TMUX_PANE"]
    );
    assert_both_refused(&fx, "root", &prefix);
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

const HINT_CONFLICT: &str = "caller conflicts with a team record";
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
