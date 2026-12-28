// r6-hermetic-static-guard: real-machine isolation. Every case runs the real CLI inside HermeticTestEnv, with
// a private HOME, TMUX_TMPDIR and registry. Every leader is a /bin/cat on the fixture's own tmux servers, and
// TEAM_AGENT_WORKSPACE is never inherited. No model is called.
//! M66: a workspace directory is enough to write to its leader when exactly one leader is live there.
//!
//! - `send leader` with no team counts the live leaders of the target workspace from its runtime state. One is
//!   chosen, several are refused with a command for each, none leaves the old selection rules as they were.
//! - `leaders` prints only the directory of a workspace with one live leader. With several it prints who is under
//!   whom and the command that reaches each.
//! - One conversation that leads several teams is one leader.
//!
//! `r_*` cases are RED before the change; `g_*` cases are guards that are green before and after it.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;

use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};

use hermetic_guard::{fixture_tmux_binary, short_tmux_socket, HermeticTestEnv};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const ROW_FIELDS: [&str; 10] = [
    "pane_id", "provider", "provider_attribution", "pane_current_command", "leader_session_uuid",
    "tmux_endpoint", "workspace", "team_key", "status", "send_hint",
];

fn next() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

fn hex(s: &str, bytes: usize) -> String {
    Sha256::digest(s.as_bytes())[..bytes].iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone)]
struct Pane {
    socket: PathBuf,
    session: String,
    id: String,
    pid: u32,
}

/// A second path to a socket. Removed on drop.
struct Link(PathBuf);
impl Link {
    fn to(socket: &Path) -> Self {
        let path = short_tmux_socket("m66-link");
        std::os::unix::fs::symlink(socket, &path).unwrap();
        Self(path)
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Fx {
    env: HermeticTestEnv,
    tmux: PathBuf,
    /// A directory with no team, where outside commands run.
    outside: PathBuf,
}

impl Fx {
    /// Commands run from a plain process that belongs to no team.
    fn new(tag: &str) -> Self {
        Self::with(HermeticTestEnv::enter(&format!("m66-{tag}")))
    }

    /// Commands run inside the fixture's own caller pane.
    fn in_pane(tag: &str) -> Self {
        Self::with(HermeticTestEnv::for_subprocess_with_leader(&format!("m66-{tag}")))
    }

    fn with(env: HermeticTestEnv) -> Self {
        std::fs::create_dir_all(env.root().join("bin")).unwrap();
        std::os::unix::fs::symlink("/bin/cat", env.root().join("bin/codex")).unwrap();
        let outside = env.workspace("outside");
        Self { env, tmux: fixture_tmux_binary(), outside }
    }

    fn tmux(&self, socket: &Path, args: &[&str]) -> String {
        let out = Command::new(&self.tmux).arg("-S").arg(socket).args(["-f", "/dev/null"]).args(args)
            .env_remove("TMUX").env_remove("TMUX_PANE").output().expect("run fixture tmux");
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn server(&self, tag: &str) -> PathBuf {
        let socket = short_tmux_socket(&format!("m66-{tag}"));
        self.tmux(&socket, &["new-session", "-d", "-s", "keep", "sleep", "900"]);
        self.env.register_owned_tmux_socket(&socket);
        socket
    }

    /// A live leader pane.
    fn pane(&self, socket: &Path) -> Pane {
        let session = format!("leader-{}", next());
        let (root, codex) = (self.env.root().display().to_string(), self.env.root().join("bin/codex").display().to_string());
        let made = self.tmux(socket, &["new-session", "-d", "-s", &session, "-c", &root, "-P", "-F", "#{pane_id} #{pane_pid}", &codex, "-u"]);
        let (id, pid) = made.split_once(' ').expect("pane id and pid");
        let pid = pid.parse().unwrap();
        self.env.register_owned_pid(pid);
        Pane { socket: socket.to_path_buf(), session, id: id.to_string(), pid }
    }

    fn receiver(pane: &Pane) -> Value {
        json!({
            "mode": "direct_tmux", "status": "attached", "provider": "codex", "pane_id": pane.id,
            "session_name": pane.session, "pane_pid": pane.pid, "leader_session_uuid": hex(&pane.session, 16),
            "tmux_socket": pane.socket, "owner_epoch": 1, "attached_at": "2026-12-26T00:00:00Z",
            "discovery": "claim_leader"
        })
    }

    /// Records `team` in the workspace state only. The first team recorded is the active one.
    /// `extra` is merged into the team record.
    fn state(&self, ws: &Path, team: &str, receiver: Value, extra: Value) {
        let mut state = read_state(ws).unwrap_or_else(|| json!({"active_team_key": team, "teams": {}}));
        let mut record = json!({
            "team_key": team, "status": "alive", "workspace": ws, "team_dir": ws, "agents": {},
            "owner_epoch": 1, "leader_receiver": receiver
        });
        for (key, value) in extra.as_object().unwrap() {
            record[key] = value.clone();
        }
        state["teams"][team] = record;
        write_state(ws, &state);
    }

    /// Records `team` led by `pane` and registers it on the host.
    fn team(&self, ws: &Path, team: &str, pane: &Pane, extra: Value) {
        self.state(ws, team, Self::receiver(pane), extra);
        self.register(ws, team, pane, 1);
    }

    fn register(&self, ws: &Path, team: &str, pane: &Pane, epoch: u64) {
        let hash = hex(&ws.display().to_string(), 6);
        let short = ws.file_name().unwrap().to_str().unwrap();
        let entry = json!({
            "schema_version": 1, "delivery_name": team, "qualified_name": format!("{short}/{team}"),
            "stable_qualified_name": format!("{hash}/{team}"), "aliases": [], "workspace": ws,
            "workspace_hash": hash, "workspace_short": short, "team_key": team, "transport_kind": "direct_tmux",
            "channel": Self::receiver(pane), "owner_epoch": epoch, "attached_at": "2026-12-26T00:00:00Z",
            "updated_at": "2026-12-26T00:00:00Z", "source": "claim-leader", "status": "attached"
        });
        let path = self.env.home().join(".team-agent/leaders").join(format!("{hash}__{team}.json"));
        std::fs::write(path, serde_json::to_vec_pretty(&entry).unwrap()).unwrap();
    }

    /// Fixture workspaces live under the system temp dir, which the default view hides, so commands get a
    /// private TMPDIR. `path`, if given, comes first on PATH.
    fn cli(&self, cwd: &Path, args: &[&str], path: Option<&Path>) -> Output {
        let tmp = self.env.root().join("listing-tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp = tmp.display().to_string();
        let mut env = vec![("TMPDIR", tmp.as_str())];
        let search = path.map(|dir| format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()));
        env.extend(search.as_deref().map(|search| ("PATH", search)));
        self.env.run_cli_env(cwd, args, &env)
    }

    #[track_caller]
    fn text(&self, args: &[&str]) -> String {
        let out = self.cli(&self.outside, args, None);
        assert!(out.status.success(), "{args:?} exits 0: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_string()
    }

    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        parse(&self.cli(&self.outside, args, None))
    }

    /// Mails `token` to the leader of `ws` from outside, naming no team.
    fn mail(&self, ws: &Path, token: &str) -> Output {
        self.cli(&self.outside, &["send", "leader", token, "--workspace", ws.to_str().unwrap(), "--mailbox", "--json"], None)
    }

    /// A directory holding only a `tmux` shim that logs each call's arguments and then runs `body`.
    fn tmux_shim(&self, body: &str) -> (PathBuf, PathBuf) {
        let dir = self.env.root().join(format!("shim-{}", next()));
        std::fs::create_dir_all(&dir).unwrap();
        let (log, shim) = (dir.join("calls"), dir.join("tmux"));
        std::fs::write(&log, "").unwrap();
        std::fs::write(&shim, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{body}\nexec '{}' \"$@\"\n", log.display(), self.tmux.display())).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, log)
    }

    /// Five live leaders. `root` also leads `zeta`; `kid` and `kin` are under `root`, `grand` under `kid`.
    fn family(&self, ws: &Path) -> Vec<Pane> {
        let socket = self.server("family");
        let panes: Vec<_> = (0..5).map(|_| self.pane(&socket)).collect();
        for (team, pane, extra) in [
            ("root", 0, json!({})),
            ("zeta", 0, json!({})),
            ("grand", 1, json!({"parent_team_key": "kid"})),
            ("kin", 2, json!({"parent_team_key": "root"})),
            ("kid", 3, json!({"parent_team_key": "root"})),
            ("aside", 4, json!({})),
        ] {
            self.team(ws, team, &panes[pane], extra);
        }
        panes
    }
}

/// `family` in display order: indent and team.
const FAMILY: [(usize, &str); 5] = [(2, "aside"), (2, "root"), (4, "kid"), (6, "grand"), (4, "kin")];

fn state_path(ws: &Path) -> PathBuf {
    ws.join(".team/runtime/state.json")
}

fn read_state(ws: &Path) -> Option<Value> {
    std::fs::read(state_path(ws)).ok().map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

fn write_state(ws: &Path, state: &Value) {
    let path = state_path(ws);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec_pretty(state).unwrap()).unwrap();
}

fn set_active(ws: &Path, team: &str) {
    let mut state = read_state(ws).unwrap();
    state["active_team_key"] = json!(team);
    write_state(ws, &state);
}

fn node() -> Value {
    json!({"kind": "node", "owner_epoch": 1})
}

#[track_caller]
fn parse(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("not JSON: {e}: {out:?}"))
}

fn rows(v: &Value) -> Vec<Value> {
    v["leaders"].as_array().cloned().unwrap_or_default()
}

/// Every `team/recipient` mailbox of the workspace that holds `token`.
fn stored(ws: &Path, token: &str) -> Vec<String> {
    let inbox = ws.join(".team/inbox");
    let mut found = BTreeSet::new();
    let mut stack = vec![inbox.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if std::fs::read_to_string(&path).is_ok_and(|text| text.contains(token)) {
                found.insert(path.parent().unwrap().strip_prefix(&inbox).unwrap().display().to_string());
            }
        }
    }
    found.into_iter().collect()
}

fn command(ws: &Path, team: &str) -> String {
    format!("team-agent send leader 'message' --workspace '{}' --team '{team}'", ws.display())
}

/// The leader lines of a text view: indent, label (team, and what is said about it) and command. The label
/// and the command are at least two spaces apart; how wide that gap is, is not part of the contract.
fn leader_lines(text: &str) -> Vec<(usize, String, String)> {
    text.lines()
        .filter_map(|line| {
            let (label, command) = line.split_at(line.find("  team-agent send leader ")?);
            let indent = label.len() - label.trim_start().len();
            Some((indent, label.trim().to_string(), command.trim_start().to_string()))
        })
        .collect()
}

fn expected_lines(ws: &Path, lines: &[(usize, &str)]) -> Vec<(usize, String, String)> {
    lines.iter().map(|(indent, team)| (*indent, team.to_string(), command(ws, team))).collect()
}

/// `line` names `count` and the workspace.
fn names_count_and_workspace(line: &str, count: usize, ws: &Path) -> bool {
    let ws = ws.display().to_string();
    line.contains(&ws) && line.replace(&ws, "").split(|c: char| !c.is_ascii_digit()).any(|n| n == count.to_string())
}

#[track_caller]
fn assert_mailed(out: &Output, ws: &Path, team: &str, token: &str) {
    assert!(out.status.success(), "mailing the leader of {team} exits 0: {out:?}");
    let v = parse(out);
    assert_eq!((&v["ok"], &v["status"]), (&json!(true), &json!("stored")), "{v:#}");
    assert_eq!(stored(ws, token), [format!("{team}/leader")], "{v:#}");
}

// ---- 1. leaders -----------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_one_live_leader_is_shown_as_its_directory_alone() {
    let fx = Fx::new("sole");
    let ws = fx.env.workspace("sole");
    let socket = fx.server("sole");
    let pane = fx.pane(&socket);
    fx.team(&ws, "crew", &pane, json!({}));
    // Neither a second team of the same conversation nor a team whose leader is gone makes a second leader.
    fx.team(&ws, "also", &pane, json!({"parent_team_key": "crew"}));
    fx.state(&ws, "gone", Fx::receiver(&Pane { id: "%9999".into(), ..pane.clone() }), json!({}));
    fx.state(&ws, "stopped", Fx::receiver(&fx.pane(&socket)), json!({"status": "shutdown"}));
    let ws_s = ws.display().to_string();
    for args in [vec!["leaders"], vec!["leaders", "--workspace", &ws_s], vec!["leaders", "--search", "also"]] {
        assert_eq!(fx.text(&args), ws_s, "{args:?}");
    }
    // JSON has one row per leader too; the row names both teams (M75).
    let v = fx.json(&["leaders", "--json"]);
    let listed: Vec<_> = rows(&v).iter().map(|row| (row["team_key"].clone(), row["team_keys"].clone())).collect();
    assert_eq!(listed, [(json!("crew"), json!(["also", "crew"]))], "{v:#}");
}

#[test]
#[serial(env)]
fn r_several_live_leaders_are_shown_as_a_tree_with_a_command_for_each() {
    let fx = Fx::new("tree");
    let ws = fx.env.workspace("tree");
    fx.family(&ws);
    let text = fx.text(&["leaders"]);
    assert_eq!(text.lines().next(), Some(format!("{} (5 live leaders)", ws.display()).as_str()), "{text}");
    assert_eq!(leader_lines(&text), expected_lines(&ws, &FAMILY), "{text}");
    assert_eq!(text.lines().count(), 6, "nothing else is said:\n{text}");
}

#[test]
#[serial(env)]
fn r_a_printed_command_runs_as_it_is_and_reaches_that_leader() {
    let fx = Fx::new("paste");
    let ws = fx.env.workspace("it's a $HOME");
    let socket = fx.server("paste");
    for team in ["one", "two"] {
        fx.team(&ws, team, &fx.pane(&socket), json!({}));
    }
    let text = fx.text(&["leaders"]);
    let lines = leader_lines(&text);
    assert_eq!(lines.len(), 2, "{text}");
    for (n, (_, team, command)) in lines.iter().enumerate() {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", command]).current_dir(&fx.outside);
        fx.env.configure_command(&mut shell);
        let out = shell.output().unwrap();
        // Whether this stand-in pane accepts typed text is not the question; the mailbox is.
        let reached: Vec<_> = ["one/leader", "two/leader"][..=n].to_vec();
        assert_eq!(stored(&ws, "message"), reached, "{team}: {command}: {out:?}");
    }
}

#[test]
#[serial(env)]
fn r_a_search_that_hits_one_of_several_still_shows_its_command() {
    let fx = Fx::new("search");
    let ws = fx.env.workspace("search");
    fx.family(&ws);
    for (query, label) in [("aside", "aside"), ("grand", "grand (under kid)"), ("kin", "kin (under root)")] {
        let text = fx.text(&["leaders", "--search", query]);
        assert_eq!(text.lines().next(), Some(format!("{} (5 live leaders)", ws.display()).as_str()), "{query}: {text}");
        assert_eq!(leader_lines(&text), [(2, label.to_string(), command(&ws, query))], "{query}: {text}");
    }
}

#[test]
#[serial(env)]
fn r_live_leaders_that_cannot_be_listed_still_count() {
    let fx = Fx::new("count");
    let socket = fx.server("count");
    let counted = |tag: &str, add: &dyn Fn(&Path)| {
        let ws = fx.env.workspace(tag);
        fx.team(&ws, "crew", &fx.pane(&socket), json!({}));
        add(&ws);
        (fx.text(&["leaders", "--workspace", ws.to_str().unwrap()]), ws)
    };
    let unregistered = counted("unregistered", &|ws| fx.state(ws, "quiet", Fx::receiver(&fx.pane(&socket)), json!({})));
    // The count reads the workspace state, so an out-of-date registration doesn't remove the leader from it.
    let outdated = counted("outdated", &|ws| {
        let pane = fx.pane(&socket);
        let mut receiver = Fx::receiver(&pane);
        receiver["owner_epoch"] = json!(2);
        fx.state(ws, "quiet", receiver, json!({"owner_epoch": 2}));
        fx.register(ws, "quiet", &pane, 1);
    });
    let node_led = counted("node", &|ws| fx.state(ws, "quiet", node(), json!({"team_owner": node()})));
    for (text, ws) in [&unregistered, &outdated, &node_led] {
        assert_eq!(text.lines().next(), Some(format!("{} (2 live leaders)", ws.display()).as_str()), "{text}");
        assert_eq!(leader_lines(text), expected_lines(ws, &[(2, "crew")]), "{text}");
    }
    // Two records of one node team that disagree prove no leader.
    let (text, ws) = counted("mismatch", &|ws| {
        fx.state(ws, "quiet", node(), json!({"team_owner": {"kind": "node", "owner_epoch": 2}}));
    });
    assert_eq!(text, ws.display().to_string());
}

#[test]
#[serial(env)]
fn r_broken_or_indirect_parents_never_lose_a_leader() {
    let fx = Fx::new("parents");
    let socket = fx.server("parents");
    let parent = |key: &str| json!({"parent_team_key": key});

    let ws = fx.env.workspace("broken");
    for (team, up) in [("a-loop", "b-loop"), ("b-loop", "a-loop"), ("lost", "nowhere"), ("own", "own")] {
        fx.team(&ws, team, &fx.pane(&socket), parent(up));
    }
    let text = fx.text(&["leaders", "--workspace", ws.to_str().unwrap()]);
    let flat = [(2, "a-loop"), (2, "b-loop"), (2, "lost"), (2, "own")];
    assert_eq!(leader_lines(&text), expected_lines(&ws, &flat), "{text}");

    // The parent team's leader is gone, or is the same conversation: the next leader above is the one.
    let ws = fx.env.workspace("indirect");
    let twice = fx.pane(&socket);
    fx.team(&ws, "top", &fx.pane(&socket), json!({}));
    fx.state(&ws, "gone", Fx::receiver(&Pane { id: "%9999".into(), ..twice.clone() }), parent("top"));
    fx.team(&ws, "below", &fx.pane(&socket), parent("gone"));
    fx.team(&ws, "first", &twice, parent("second"));
    fx.team(&ws, "second", &twice, parent("top"));
    let text = fx.text(&["leaders", "--workspace", ws.to_str().unwrap()]);
    assert_eq!(leader_lines(&text), expected_lines(&ws, &[(2, "top"), (4, "below"), (4, "first")]), "{text}");
}

#[test]
#[serial(env)]
fn r_text_and_json_both_list_one_entry_per_leader() {
    let fx = Fx::new("cap");
    let ws = fx.env.workspace("cap");
    let socket = fx.server("cap");
    let teams: Vec<_> = (0..8).map(|n| format!("team-{n}")).collect();
    let first = fx.pane(&socket);
    fx.team(&ws, &teams[0], &first, json!({}));
    for team in &teams[1..] {
        fx.team(&ws, team, &fx.pane(&socket), json!({}));
    }
    fx.team(&ws, "zeta", &first, json!({}));
    let v = fx.json(&["leaders", "--json"]);
    // Nine registrations, eight leaders.
    let listed: Vec<_> = rows(&v).iter().map(|row| row["team_key"].as_str().unwrap().to_string()).collect::<BTreeSet<_>>().into_iter().collect();
    assert_eq!((rows(&v).len(), listed), (8, teams.clone()), "{v:#}");
    for row in rows(&v) {
        let both = (row["team_key"] == "team-0").then(|| json!(["team-0", "zeta"]));
        assert_eq!(row.get("team_keys"), both.as_ref(), "only a leader of several teams names them: {row:#}");
    }
    assert!(v.get("total").is_none() && v.get("hint").is_none(), "nothing is cut: {v:#}");
    let text = fx.text(&["leaders"]);
    let expected: Vec<_> = teams.iter().map(|team| (2, team.as_str())).collect();
    assert_eq!(leader_lines(&text), expected_lines(&ws, &expected), "{text}");
    assert_eq!(text.lines().count(), 9, "the workspace and its eight leaders:\n{text}");
}

#[test]
#[serial(env)]
fn r_json_rows_carry_a_recorded_parent_and_team_keys_and_nothing_else_new() {
    let fx = Fx::new("json");
    let ws = fx.env.workspace("json");
    let panes = fx.family(&ws);
    fx.team(&ws, "orphan", &Pane { id: "%9999".into(), ..panes[0].clone() }, json!({"parent_team_key": "nowhere"}));
    let v = fx.json(&["leaders", "--all", "--json"]);
    assert_eq!(v["schema"], "team-agent.leaders.v2");
    // Five live leaders, one of which leads two teams, and one stale registration.
    assert_eq!(rows(&v).len(), 6, "{v:#}");
    for row in rows(&v) {
        let parent = match row["team_key"].as_str().unwrap() {
            "kid" | "kin" => Some("root"),
            "grand" => Some("kid"),
            "orphan" => Some("nowhere"),
            _ => None,
        };
        assert_eq!(row.get("parent_team_key"), parent.map(|key| json!(key)).as_ref(), "{row:#}");
        let mut fields = BTreeSet::from(ROW_FIELDS);
        fields.extend(parent.map(|_| "parent_team_key"));
        fields.extend((row["status"] == "STALE").then_some("stale_reason"));
        let several = (row["team_key"] == "root").then(|| json!(["root", "zeta"]));
        fields.extend(several.as_ref().map(|_| "team_keys"));
        assert_eq!(row.get("team_keys"), several.as_ref(), "{row:#}");
        assert_eq!(row.as_object().unwrap().keys().map(String::as_str).collect::<BTreeSet<_>>(), fields, "{row:#}");
    }
}

#[test]
#[serial(env)]
fn r_leaders_help_matches_the_catalog() {
    let fx = Fx::new("help");
    let catalog: Vec<Value> = serde_json::from_str(include_str!("fixtures/wp_t7/catalog.json")).unwrap();
    let golden = catalog.iter().find(|row| row["argv"] == json!(["leaders", "--help"])).unwrap();
    let out = fx.cli(&fx.outside, &["leaders", "--help"], None);
    assert_eq!(String::from_utf8(out.stdout).unwrap(), golden["stdout"].as_str().unwrap());
}

// ---- 2. send leader without a team ----------------------------------------------------------------

/// One live leader among teams that have none; the active team is one of those.
fn one_live(fx: &Fx, tag: &str) -> (PathBuf, Pane) {
    let ws = fx.env.workspace(tag);
    let socket = fx.server(tag);
    let live = fx.pane(&socket);
    fx.state(&ws, "gone", Fx::receiver(&Pane { id: "%9999".into(), ..live.clone() }), json!({}));
    fx.state(&ws, "aside", Value::Null, json!({"agents": {"w": {"status": "stopped", "provider": "fake"}}}));
    fx.state(&ws, "stopped", Fx::receiver(&fx.pane(&socket)), json!({"status": "shutdown"}));
    // Not registered on the host: the workspace state alone decides.
    fx.state(&ws, "live", Fx::receiver(&live), json!({}));
    (ws, live)
}

#[test]
#[serial(env)]
fn r_the_only_live_leader_is_chosen_in_every_way_of_naming_it() {
    let fx = Fx::new("one");
    let (ws, _) = one_live(&fx, "one");
    let (ws_s, qualified) = (ws.display().to_string(), format!("{}::leader", ws.display()));
    let mut wrong = Vec::new();
    for (token, args) in [
        ("tok-positional", vec!["send", "leader", "tok-positional", "--workspace", &ws_s]),
        ("tok-to-name", vec!["send", "--to-name", "leader", "tok-to-name", "--workspace", &ws_s]),
        ("tok-targets", vec!["send", "--targets", "leader", "tok-targets", "--workspace", &ws_s]),
        ("tok-qualified", vec!["send", &qualified, "tok-qualified"]),
    ] {
        let out = fx.cli(&fx.outside, &[&args[..], &["--mailbox", "--json"]].concat(), None);
        if !out.status.success() || stored(&ws, token) != ["live/leader"] {
            wrong.push(format!("{token}: exit {:?}, stored in {:?}: {}", out.status.code(), stored(&ws, token), String::from_utf8_lossy(&out.stdout)));
        }
    }
    // Without --mailbox the same leader is chosen, whatever its pane then does with the text.
    fx.cli(&fx.outside, &["send", "leader", "tok-typed", "--workspace", &ws_s, "--json"], None);
    if stored(&ws, "tok-typed") != ["live/leader"] {
        wrong.push(format!("tok-typed: stored in {:?}", stored(&ws, "tok-typed")));
    }
    assert!(wrong.is_empty(), "the one live leader gets the message:\n{}", wrong.join("\n"));
}

#[test]
#[serial(env)]
fn r_one_conversation_with_several_teams_is_one_leader() {
    let fx = Fx::new("group");
    let ws = fx.env.workspace("group");
    let socket = fx.server("group");
    let pane = fx.pane(&socket);
    let link = Link::to(&socket);
    fx.state(&ws, "gone", Fx::receiver(&Pane { id: "%9999".into(), ..pane.clone() }), json!({}));
    fx.state(&ws, "second", Fx::receiver(&pane), json!({}));
    // The same server by another path.
    fx.state(&ws, "first", Fx::receiver(&Pane { socket: link.0.clone(), ..pane.clone() }), json!({}));
    // The active team stands for the leader if it leads it, else its first team by key does.
    for (active, chosen) in [("second", "second"), ("first", "first"), ("gone", "first")] {
        set_active(&ws, active);
        let token = format!("tok-active-{active}");
        assert_mailed(&fx.mail(&ws, &token), &ws, chosen, &token);
    }
}

#[test]
#[serial(env)]
fn r_a_leader_whose_server_does_not_answer_is_not_counted() {
    let fx = Fx::new("mute");
    let ws = fx.env.workspace("mute");
    let (mute, open) = (fx.server("mute"), fx.server("open"));
    fx.state(&ws, "mute", Fx::receiver(&fx.pane(&mute)), json!({}));
    fx.state(&ws, "open", Fx::receiver(&fx.pane(&open)), json!({}));
    let (dir, log) = fx.tmux_shim(&format!(
        "case \" $* \" in *'{}'*) echo 'error connecting to it (Permission denied)' >&2; exit 1;; esac", mute.display()));
    let args = ["send", "leader", "tok-mute", "--workspace", ws.to_str().unwrap(), "--mailbox", "--json"];
    let out = fx.cli(&fx.outside, &args, Some(&dir));
    assert_mailed(&out, &ws, "open", "tok-mute");
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(calls.contains(mute.to_str().unwrap()), "fixture: the send used the shim: {calls:?}");
}

#[test]
#[serial(env)]
fn r_several_live_leaders_are_refused_with_a_command_for_each_and_no_effect() {
    let fx = Fx::new("many");
    let ws = fx.env.workspace("many");
    let panes = fx.family(&ws);
    let mut state = read_state(&ws).unwrap();
    state["teams"]["root"]["agents"] = json!({"w": {"status": "stopped", "provider": "fake"}});
    write_state(&ws, &state);
    // What an old coordinator left behind is not cleaned up by a refused send.
    let runtime = ws.join(".team/runtime");
    std::fs::write(runtime.join("coordinator.pid"), "999999").unwrap();
    let files = || ["state.json", "coordinator.pid"].map(|name| std::fs::read(runtime.join(name)).ok());
    let before = files();

    let ws_s = ws.display().to_string();
    let qualified = format!("{ws_s}::leader");
    for args in [
        vec!["send", "leader", "tok-secret", "--workspace", &ws_s],
        vec!["send", "leader", "tok-secret", "--workspace", &ws_s, "--mailbox"],
        vec!["send", &qualified, "tok-secret"],
        // One address that can't be settled holds back the others.
        vec!["send", "--targets", "w,leader", "tok-secret", "--workspace", &ws_s, "--mailbox"],
    ] {
        let out = fx.cli(&fx.outside, &[&args[..], &["--json"]].concat(), None);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        let v = parse(&out);
        assert_eq!((&v["ok"], &v["status"], &v["reason"]), (&json!(false), &json!("refused"), &json!("name_ambiguous")), "{args:?}: {v:#}");
        let error = v["error"].as_str().unwrap();
        assert!(error.lines().count() == 1 && names_count_and_workspace(error, 5, &ws), "{args:?}: {error}");
        let candidates = v["candidates"].as_array().unwrap();
        let got: Vec<_> = candidates.iter().map(|c| (c["team_key"].clone(), c["agent_id"].clone(), c["command"].clone(), c.get("parent_team_key").cloned())).collect();
        let expected: Vec<_> = FAMILY.iter().map(|(_, team)| {
            let parent = match *team { "kid" | "kin" => Some(json!("root")), "grand" => Some(json!("kid")), _ => None };
            (json!(team), json!("leader"), json!(command(&ws, team)), parent)
        }).collect();
        assert_eq!(got, expected, "{args:?}: {v:#}");
        assert!(candidates.iter().all(|c| c["name"].is_string() && c.get("advisory").is_some()), "{args:?}: {v:#}");
        let keys: BTreeSet<_> = v["available_team_keys"].as_array().unwrap().iter().map(|k| k.as_str().unwrap()).collect();
        assert_eq!(keys, FAMILY.iter().map(|(_, team)| *team).collect(), "{args:?}: {v:#}");
        assert!(!format!("{out:?}").contains("tok-secret"), "the message is not repeated: {out:?}");
    }
    assert_eq!(stored(&ws, "tok-secret"), Vec::<String>::new());
    assert!(files() == before, "a refused send changed the workspace");
    for pane in &panes {
        let screen = fx.tmux(&pane.socket, &["capture-pane", "-p", "-t", &pane.id]);
        assert!(!screen.contains("tok-secret"), "{screen}");
    }
}

#[test]
#[serial(env)]
fn r_the_text_refusal_shows_the_same_tree_as_leaders() {
    let fx = Fx::new("human");
    let ws = fx.env.workspace("human");
    fx.family(&ws);
    let out = fx.cli(&fx.outside, &["send", "leader", "tok-secret", "--workspace", ws.to_str().unwrap()], None);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let first = text.lines().find(|line| !line.trim().is_empty()).unwrap();
    assert!(names_count_and_workspace(first, 5, &ws), "{text}");
    assert_eq!(leader_lines(&text), expected_lines(&ws, &FAMILY), "{text}");
    let after = text.rsplit("team-agent send leader ").next().unwrap();
    assert!(after.contains("Nothing was sent"), "said after the commands:\n{text}");
    assert!(!text.contains("tok-secret") && stored(&ws, "tok-secret").is_empty(), "{text}");
}

#[test]
#[serial(env)]
fn r_a_refusal_names_every_live_leader() {
    let fx = Fx::new("ten");
    let ws = fx.env.workspace("ten");
    let socket = fx.server("ten");
    for n in 0..9 {
        fx.state(&ws, &format!("team-{n}"), Fx::receiver(&fx.pane(&socket)), json!({}));
    }
    fx.state(&ws, "node", node(), json!({"team_owner": node()}));
    let v = parse(&fx.mail(&ws, "tok-ten"));
    assert_eq!(v["reason"], "name_ambiguous", "{v:#}");
    let teams: Vec<_> = std::iter::once("node".to_string()).chain((0..9).map(|n| format!("team-{n}"))).collect();
    let got: Vec<_> = v["candidates"].as_array().unwrap().iter().map(|c| (c["team_key"].clone(), c["command"].clone())).collect();
    let expected: Vec<_> = teams.iter().map(|team| (json!(team), json!(command(&ws, team)))).collect();
    assert_eq!(got, expected, "not cut to eight, a team led by a mailbox included: {v:#}");
}

#[test]
fn r_a_member_that_names_only_another_workspace_gets_the_same_count() {
    let fx = Fx::in_pane("abroad");
    let home = member_workspace(&fx);
    let (other, _) = one_live(&fx, "abroad");
    let args = ["send", "leader", "tok-abroad", "--workspace", other.to_str().unwrap(), "--mailbox", "--json"];
    assert_mailed(&fx.cli(&home, &args, None), &other, "live", "tok-abroad");
    assert_eq!(stored(&home, "tok-abroad"), Vec::<String>::new());
}

// ---- 3. What stays as it was ----------------------------------------------------------------------

/// Two live leaders, `crew` and `other`, the latter active. The caller's pane is a member of `crew`.
fn member_workspace(fx: &Fx) -> PathBuf {
    let ws = fx.env.workspace("home");
    let socket = fx.server("home");
    let mut seat = json!({"status": "running", "provider": "fake"});
    fx.env.bind_worker(&mut seat);
    fx.state(&ws, "other", Fx::receiver(&fx.pane(&socket)), json!({}));
    fx.state(&ws, "crew", Fx::receiver(&fx.pane(&socket)), json!({"agents": {"w": seat}}));
    ws
}

/// One `send_message` to `leader`, mailbox only, through a tool server started by the caller's pane.
fn tool_send(fx: &Fx, ws: &Path, token: &str) -> Value {
    let mut server = Command::new(BIN);
    server.args(["mcp-server", "--workspace"]).arg(ws).current_dir(ws);
    fx.env.configure_command(&mut server);
    let mut child = server.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "send_message",
        "arguments": {"to": "leader", "content": token, "mailbox": true}}});
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}\n{call}", json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["id"] == 2).unwrap_or_else(|| panic!("no tool answer: {out:?}"))
}

#[test]
fn g_a_member_still_writes_to_the_leader_of_its_own_team() {
    let fx = Fx::in_pane("member");
    let ws = member_workspace(&fx);
    assert_mailed(&fx.cli(&ws, &["send", "leader", "tok-member", "--mailbox", "--json"], None), &ws, "crew", "tok-member");
    let sent = tool_send(&fx, &ws, "tok-tool");
    assert_eq!(stored(&ws, "tok-tool"), ["crew/leader"], "{sent:#}");
}

#[test]
fn g_a_bound_leader_still_writes_within_its_own_team() {
    let fx = Fx::in_pane("bound");
    let ws = fx.env.workspace("bound");
    let mut seat = json!({"provider": "codex"});
    fx.env.bind_worker(&mut seat);
    let own = Pane {
        socket: seat["native_endpoint"].as_str().unwrap().into(),
        session: "fixture-caller".into(),
        id: seat["pane_id"].as_str().unwrap().into(),
        pid: u32::try_from(seat["pane_pid"].as_u64().unwrap()).unwrap(),
    };
    let mut receiver = Fx::receiver(&own);
    receiver["pane_birth_identity"] = seat["pane_birth_identity"].clone();
    fx.state(&ws, "other", Fx::receiver(&fx.pane(&fx.server("bound"))), json!({}));
    fx.state(&ws, "crew", receiver.clone(), json!({"team_owner": receiver}));
    assert_mailed(&fx.cli(&ws, &["send", "leader", "tok-bound", "--mailbox", "--json"], None), &ws, "crew", "tok-bound");
}

#[test]
#[serial(env)]
fn g_a_named_team_is_used_however_many_leaders_are_live() {
    let fx = Fx::new("named");
    let ws = fx.env.workspace("named");
    fx.family(&ws);
    let (ws_s, qualified) = (ws.display().to_string(), format!("{}::kid/leader", ws.display()));
    for (token, args) in [
        ("tok-team", vec!["send", "leader", "tok-team", "--workspace", &ws_s, "--team", "kid"]),
        ("tok-address", vec!["send", &qualified, "tok-address"]),
        ("tok-to-leader", vec!["send", "--to-leader", "kid", "tok-to-leader"]),
    ] {
        assert_mailed(&fx.cli(&fx.outside, &[&args[..], &["--mailbox", "--json"]].concat(), None), &ws, "kid", token);
    }
}

#[test]
#[serial(env)]
fn g_with_no_live_leader_the_old_rules_choose() {
    let fx = Fx::new("none");
    let ws = fx.env.workspace("none");
    let gone = Pane { id: "%9999".into(), ..fx.pane(&fx.server("none")) };
    fx.state(&ws, "active", Fx::receiver(&gone), json!({}));
    fx.state(&ws, "stopped", Fx::receiver(&gone), json!({"status": "shutdown"}));
    assert_mailed(&fx.mail(&ws, "tok-none"), &ws, "active", "tok-none");
    // Two teams and nothing that prefers one of them.
    fx.state(&ws, "beside", Fx::receiver(&gone), json!({}));
    let mut state = read_state(&ws).unwrap();
    state.as_object_mut().unwrap().remove("active_team_key");
    write_state(&ws, &state);
    let out = fx.mail(&ws, "tok-unsettled");
    let v = parse(&out);
    assert_eq!((out.status.code(), &v["reason"]), (Some(1), &json!("name_ambiguous")), "{v:#}");
    assert!(v["candidates"].as_array().unwrap().iter().all(|c| c.get("command").is_none()), "{v:#}");
    assert_eq!(stored(&ws, "tok-unsettled"), Vec::<String>::new());
}

#[test]
#[serial(env)]
fn g_the_only_team_is_chosen_without_asking_tmux() {
    let fx = Fx::new("only");
    let ws = fx.env.workspace("only");
    let socket = fx.server("only");
    fx.state(&ws, "only", Fx::receiver(&fx.pane(&socket)), json!({}));
    let (dir, log) = fx.tmux_shim("");
    let args = ["send", "leader", "tok-only", "--workspace", ws.to_str().unwrap(), "--mailbox", "--json"];
    assert_mailed(&fx.cli(&fx.outside, &args, Some(&dir)), &ws, "only", "tok-only");
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains(socket.to_str().unwrap()), "{calls}");
}

#[test]
#[serial(env)]
fn g_a_workspace_alone_is_not_a_recipient() {
    let fx = Fx::new("bare");
    let (ws, _) = one_live(&fx, "bare");
    let out = fx.cli(&fx.outside, &["send", "--workspace", ws.to_str().unwrap(), "--mailbox", "--json"], None);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(!ws.join(".team/inbox").exists(), "{out:?}");
}
