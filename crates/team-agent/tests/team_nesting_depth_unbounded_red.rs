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
        let path = self.queue(seat);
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
            assert!(Instant::now() < deadline, "no response: {seat} {command}");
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
    assert_eq!(reason["reason"], "mcp.scope_refused", "{reason}");
    assert_eq!(reason["expected_agent_id"], "<missing>", "{reason}");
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
    add_pane_overlap(&fx, "other", "running", std::process::id());
    assert_both_refused(&fx, "n1", "");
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
