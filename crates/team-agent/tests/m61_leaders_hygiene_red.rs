// r6-hermetic-static-guard: real-machine isolation. Every case runs the real CLI inside HermeticTestEnv, with
// a private HOME, TMUX_TMPDIR and registry. TMUX and TMUX_PANE only ever name the fixture's own tmux servers,
// and TEAM_AGENT_WORKSPACE is never inherited. No model is called.
//! M61: the default `team-agent leaders` view lists only leaders that are still there.
//!
//! - M75 reversed the first M61 rule: a view lists every leader or refuses, see `m75_observation_snr_red`. It
//!   never shows the first eight, so there is no `total` and no `hint`. With nothing hidden, nothing is added.
//! - A leader pane left with only an idle shell is `STALE leader_provider_exited`. A program wrapped by a shell, a
//!   running script, a suspended job or an unreadable process sample keeps it LIVE.
//! - M66 reversed the third M61 rule: a LIVE leader is listed whatever its members are, closed ones included, and
//!   no member is probed for the listing. The text view is by workspace, see `m66_leader_addressing_red`.
//!
//! `r_*` cases are RED before the fix; `g_*` cases are guards that are green before and after it.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};

use hermetic_guard::{fixture_tmux_binary, short_tmux_socket, HermeticTestEnv};

const EMPTY_VIEW: &str = "No live leaders. Run team-agent doctor --workspace . for the current team, or team-agent claim-leader from the leader's tmux pane.";
const IDLE_BASH: &[&str] = &["/bin/bash", "--noprofile", "--norc", "-i"];

fn next() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

fn hex(s: &str, bytes: usize) -> String {
    Sha256::digest(s.as_bytes())[..bytes].iter().map(|b| format!("{b:02x}")).collect()
}

/// The text of a workspace with `n` live leaders that shows `teams`, none of which has a leader above it.
/// Runs of spaces are collapsed: the contract fixes the parts of a line, not the column they start in.
fn workspace_lines(ws: &Path, n: usize, teams: &[&str]) -> Vec<String> {
    let ws = ws.display();
    let mut lines = vec![format!("{ws} ({n} live leaders)")];
    lines.extend(teams.iter().map(|team| format!("{team} team-agent send leader 'message' --workspace '{ws}' --team '{team}'")));
    lines
}

fn collapsed(text: &str) -> Vec<String> {
    text.lines().map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")).collect()
}

#[track_caller]
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "fixture: timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn ps(field: &str, pid: u32) -> String {
    let out = Command::new("ps").args(["-o", field, "-p", &pid.to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A live pane on a fixture-owned tmux server.
#[derive(Clone)]
struct Pane {
    socket: PathBuf,
    session: String,
    id: String,
    pid: u32,
}

struct Fx {
    env: HermeticTestEnv,
    /// The CLI's HOME, which holds the registry.
    home: PathBuf,
    tmux: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(&format!("m61-{tag}"));
        let home = env.home().to_path_buf();
        Self::with(env, home)
    }

    fn with(env: HermeticTestEnv, home: PathBuf) -> Self {
        std::fs::create_dir_all(env.root().join("bin")).unwrap();
        // A provider-named live process that calls no model.
        std::os::unix::fs::symlink("/bin/cat", env.root().join("bin/codex")).unwrap();
        Self { env, home, tmux: fixture_tmux_binary() }
    }

    fn bin(&self, name: &str) -> String {
        self.env.root().join("bin").join(name).display().to_string()
    }

    fn tmux(&self, socket: &Path, args: &[&str]) -> String {
        let out = Command::new(&self.tmux).arg("-S").arg(socket).args(["-f", "/dev/null"]).args(args)
            .env_remove("TMUX").env_remove("TMUX_PANE").output().expect("run fixture tmux");
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn server(&self, tag: &str) -> PathBuf {
        let socket = short_tmux_socket(&format!("m61-{tag}"));
        self.tmux(&socket, &["new-session", "-d", "-s", "keep", "sleep", "900"]);
        self.env.register_owned_tmux_socket(&socket);
        socket
    }

    /// A pane that execs `argv` directly, with no shell in between.
    fn pane(&self, socket: &Path, argv: &[&str]) -> Pane {
        assert!(argv.len() > 1, "fixture: tmux runs a single word through a shell");
        let session = format!("leader-{}", next());
        let root = self.env.root().display().to_string();
        let mut args = vec!["new-session", "-d", "-s", &session, "-c", &root, "-P", "-F", "#{pane_id} #{pane_pid}"];
        args.extend(argv);
        let made = self.tmux(socket, &args);
        let (id, pid) = made.split_once(' ').expect("pane id and pid");
        let pid = pid.parse().unwrap();
        self.env.register_owned_pid(pid);
        Pane { socket: socket.to_path_buf(), session, id: id.to_string(), pid }
    }

    /// A pane whose program is a live `codex`.
    fn codex(&self, socket: &Path) -> Pane {
        self.pane(socket, &[&self.bin("codex"), "-u"])
    }

    fn shows(&self, pane: &Pane) -> String {
        self.tmux(&pane.socket, &["display-message", "-p", "-t", &pane.id, "#{pane_current_command}"])
    }

    fn wait_shell(&self, pane: &Pane) {
        wait("the pane to show a shell", || matches!(self.shows(pane).as_str(), "sh" | "bash" | "zsh" | "fish"));
    }

    fn type_line(&self, pane: &Pane, line: &str) {
        self.tmux(&pane.socket, &["send-keys", "-t", &pane.id, line, "Enter"]);
    }

    fn receiver(pane: &Pane) -> Value {
        json!({
            "mode": "direct_tmux", "status": "attached", "provider": "codex", "pane_id": pane.id,
            "session_name": pane.session, "pane_pid": pane.pid, "leader_session_uuid": hex(&pane.session, 16),
            "tmux_socket": pane.socket, "owner_epoch": 1, "attached_at": "2026-12-24T00:00:00Z",
            "discovery": "claim_leader"
        })
    }

    /// Records `team` in the workspace state, led by `receiver`, and registers it on the host.
    /// `extra` is merged into the team record.
    fn team(&self, ws: &Path, team: &str, receiver: Value, extra: Value) {
        let path = ws.join(".team/runtime/state.json");
        let mut state: Value = std::fs::read(&path).ok().map_or_else(
            || json!({"active_team_key": team, "teams": {}}),
            |bytes| serde_json::from_slice(&bytes).unwrap(),
        );
        let mut record = json!({
            "team_key": team, "status": "alive", "workspace": ws, "team_dir": ws, "agents": {},
            "owner_epoch": 1, "leader_receiver": receiver
        });
        for (key, value) in extra.as_object().unwrap() {
            record[key] = value.clone();
        }
        state["teams"][team] = record;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        self.register(ws, team, team, receiver);
    }

    fn register(&self, ws: &Path, team: &str, short_name: &str, channel: Value) {
        let dir = self.home.join(".team-agent/leaders");
        std::fs::create_dir_all(&dir).unwrap();
        let hash = hex(&ws.display().to_string(), 6);
        let short = ws.file_name().unwrap().to_str().unwrap();
        let entry = json!({
            "schema_version": 1, "delivery_name": short_name, "qualified_name": format!("{short}/{team}"),
            "stable_qualified_name": format!("{hash}/{team}"), "aliases": [], "workspace": ws,
            "workspace_hash": hash, "workspace_short": short, "team_key": team, "transport_kind": "direct_tmux",
            "channel": channel, "owner_epoch": 1, "attached_at": "2026-12-24T00:00:00Z",
            "updated_at": "2026-12-24T00:00:00Z", "source": "claim-leader", "status": "attached"
        });
        std::fs::write(dir.join(format!("{hash}__{team}.json")), serde_json::to_vec_pretty(&entry).unwrap()).unwrap();
    }

    /// Gives the registration behind a listed row another short name.
    fn rename(&self, row: &Value, short_name: &str) {
        let (ws, team) = (row["workspace"].as_str().unwrap(), row["team_key"].as_str().unwrap());
        let path = self.home.join(".team-agent/leaders").join(format!("{}__{team}.json", hex(ws, 6)));
        let mut entry: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        entry["delivery_name"] = json!(short_name);
        std::fs::write(path, serde_json::to_vec_pretty(&entry).unwrap()).unwrap();
    }

    /// Fixture workspaces live under the system temp dir, which the default view hides, so the listing gets
    /// a private TMPDIR. `path`, if given, comes first on its PATH.
    fn cli(&self, cwd: &Path, args: &[&str], path: Option<&Path>) -> Output {
        let tmp = self.listing_tmp().display().to_string();
        let mut env = vec![("TMPDIR", tmp.as_str())];
        let search = path.map(|dir| format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()));
        env.extend(search.as_deref().map(|search| ("PATH", search)));
        self.env.run_cli_env(cwd, args, &env)
    }

    fn listing_tmp(&self) -> PathBuf {
        let dir = self.env.root().join("listing-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[track_caller]
    fn text(&self, args: &[&str]) -> String {
        let out = self.cli(self.env.root(), args, None);
        assert!(out.status.success(), "{args:?} exits 0: {out:?}");
        // Text output ends with an extra blank line.
        String::from_utf8(out.stdout).unwrap().trim_end().to_string()
    }

    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        self.json_with(args, None)
    }

    #[track_caller]
    fn json_with(&self, args: &[&str], path: Option<&Path>) -> Value {
        let out = self.cli(self.env.root(), args, path);
        assert!(out.status.success(), "{args:?} exits 0: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"))
    }

    /// A directory holding only a `name` shim that logs each call's arguments and then runs `body`.
    fn shim(&self, name: &str, body: &str) -> (PathBuf, PathBuf) {
        let dir = self.env.root().join(format!("shim-{}", next()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("calls");
        std::fs::write(&log, "").unwrap();
        script(&dir.join(name), &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{body}\n", log.display()));
        (dir, log)
    }
}

fn rows(v: &Value) -> Vec<Value> {
    v["leaders"].as_array().cloned().unwrap_or_default()
}

/// The row of `team`, which may be one of several teams of that row's leader.
fn row(v: &Value, team: &str) -> Option<Value> {
    rows(v).into_iter().find(|r| r["team_key"] == team || r["team_keys"].as_array().is_some_and(|keys| keys.contains(&json!(team))))
}

fn address(row: &Value) -> String {
    format!("{}::{}/leader", row["workspace"].as_str().unwrap(), row["team_key"].as_str().unwrap())
}

/// (status, stale_reason) of a listed row.
fn verdict(v: &Value, team: &str) -> (String, String) {
    let row = row(v, team).unwrap_or_else(|| panic!("{team} is not listed: {v:#}"));
    let text = |key: &str| row[key].as_str().unwrap_or("-").to_string();
    (text("status"), text("stale_reason"))
}

fn exited() -> (String, String) {
    ("STALE".into(), "leader_provider_exited".into())
}

fn live() -> (String, String) {
    ("LIVE".into(), "-".into())
}

fn keys(v: &Value) -> BTreeSet<&str> {
    v.as_object().unwrap().keys().map(String::as_str).collect()
}

// ---- 1. Every row, never the first few ------------------------------------------------------------

/// Twelve live leaders: squad-a..squad-i in the first workspace; squad-j, other-a and other-b in the second.
fn twelve(fx: &Fx) -> (PathBuf, PathBuf) {
    let socket = fx.server("many");
    let (first, second) = (fx.env.workspace("first"), fx.env.workspace("second"));
    for letter in 'a'..='j' {
        let ws = if letter == 'j' { &second } else { &first };
        fx.team(ws, &format!("squad-{letter}"), Fx::receiver(&fx.codex(&socket)), json!({}));
    }
    for team in ["other-a", "other-b"] {
        fx.team(&second, team, Fx::receiver(&fx.codex(&socket)), json!({}));
    }
    (first, second)
}

#[test]
#[serial(env)]
fn r_default_view_lists_every_live_leader() {
    let fx = Fx::new("cap");
    let (first_ws, second_ws) = twelve(&fx);
    let first = first_ws.display().to_string();
    let mut wrong = Vec::new();
    // The number in a workspace's first line counts all its leaders, whatever the search left.
    for (filter, total, in_second) in [
        (vec!["leaders"], 12, &["other-a", "other-b", "squad-j"][..]),
        (vec!["leaders", "--search", "SQUAD-"], 10, &["squad-j"]),
        (vec!["leaders", "squad-"], 10, &["squad-j"]),
        (vec!["leaders", "--workspace", first.as_str()], 9, &[]),
    ] {
        let all = rows(&fx.json(&[&filter[..], &["--all", "--json"]].concat()));
        assert_eq!(all.len(), total, "fixture: {filter:?}: {all:#?}");
        let listed = fx.json(&[&filter[..], &["--json"]].concat());
        // The same rows in the same order as --all, field for field.
        if rows(&listed) != all {
            wrong.push(format!("{filter:?}: lists {} rows, not the {total} of --all", rows(&listed).len()));
        }
        if listed.get("total").is_some() || listed.get("hint").is_some() {
            wrong.push(format!("{filter:?}: total={} hint={}", listed["total"], listed["hint"]));
        }
        // Every pane leads one team here, so leaders and rows are equally many. The text goes by workspace.
        let mut expected = workspace_lines(&first_ws, 9, &["squad-a", "squad-b", "squad-c", "squad-d", "squad-e", "squad-f", "squad-g", "squad-h", "squad-i"]);
        if !in_second.is_empty() {
            expected.extend(workspace_lines(&second_ws, 3, in_second));
        }
        let human = fx.text(&filter);
        if collapsed(&human) != expected {
            wrong.push(format!("{filter:?}: text is\n{human}"));
        }
    }
    assert!(wrong.is_empty(), "the default view lists every row left after filtering:\n{}", wrong.join("\n"));
}

#[test]
#[serial(env)]
fn g_a_leader_past_the_eighth_row_is_found_by_search_and_all_is_never_cut() {
    let fx = Fx::new("find");
    twelve(&fx);
    let all = fx.json(&["leaders", "--all", "--json"]);
    assert_eq!(rows(&all).len(), 12, "{all:#}");
    assert!(all.get("total").is_none() && all.get("hint").is_none(), "--all is not cut: {all:#}");
    let text = fx.text(&["leaders", "--all"]);
    assert!(text.lines().count() == 13 && !text.contains("showing"), "--all is not cut:\n{text}");
    for hidden in &rows(&all)[8..] {
        let team = hidden["team_key"].as_str().unwrap();
        let found = fx.json(&["leaders", "--search", team, "--json"]);
        assert_eq!(rows(&found), std::slice::from_ref(hidden), "--search {team}: {found:#}");
        assert!(found.get("total").is_none() && found.get("hint").is_none(), "one row is not cut: {found:#}");
    }
}

#[test]
#[serial(env)]
fn g_stale_view_is_never_cut() {
    let fx = Fx::new("stale");
    let ws = fx.env.workspace("stale");
    let socket = fx.server("stale");
    let mut pane = fx.codex(&socket);
    pane.id = "%9999".into();
    for n in 0..10 {
        fx.team(&ws, &format!("gone-{n}"), Fx::receiver(&pane), json!({}));
    }
    let stale = fx.json(&["leaders", "--stale", "--json"]);
    assert_eq!(rows(&stale).len(), 10, "{stale:#}");
    assert!(stale.get("total").is_none() && stale.get("hint").is_none(), "{stale:#}");
    let text = fx.text(&["leaders", "--stale"]);
    assert!(text.lines().count() == 11 && !text.contains("showing"), "{text}");
}

#[test]
#[serial(env)]
fn g_nothing_is_added_when_nothing_is_cut_or_hidden() {
    let fx = Fx::new("uncut");
    let registry = fx.home.join(".team-agent/leaders");
    let empty = fx.cli(fx.env.root(), &["leaders", "--json"], None);
    assert_eq!(
        String::from_utf8(empty.stdout).unwrap(),
        format!(
            "{{\"schema\":\"team-agent.leaders.v2\",\"ok\":true,\"registry_dir\":\"{}\",\"ambiguous_names\":[],\"leaders\":[\n\n]}}\n",
            registry.display()
        ),
        "the empty JSON listing keeps its exact bytes"
    );
    assert_eq!(fx.text(&["leaders"]), EMPTY_VIEW);
    let ws = fx.env.workspace("eight");
    let socket = fx.server("eight");
    for n in 0..8 {
        fx.team(&ws, &format!("team-{n}"), Fx::receiver(&fx.codex(&socket)), json!({}));
    }
    let v = fx.json(&["leaders", "--json"]);
    assert_eq!(keys(&v), BTreeSet::from(["schema", "ok", "registry_dir", "ambiguous_names", "leaders"]), "{v:#}");
    assert_eq!(rows(&v).len(), 8, "eight rows are not cut: {v:#}");
    let text = fx.text(&["leaders"]);
    assert_eq!(text.lines().count(), 9, "a first line and eight leaders, nothing else:\n{text}");
}

#[test]
#[serial(env)]
fn r_an_ambiguous_short_name_is_in_json_and_all_but_not_in_the_default_text() {
    let fx = Fx::new("twin");
    twelve(&fx);
    let all = rows(&fx.json(&["leaders", "--all", "--json"]));
    for (index, name) in [(0, "twin"), (3, "twin"), (8, "twin"), (5, "solo"), (9, "solo"), (10, "unseen"), (11, "unseen")] {
        fx.rename(&all[index], name);
    }
    let v = fx.json(&["leaders", "--json"]);
    assert_eq!(v["ambiguous_names"], json!(["solo", "twin", "unseen"]), "{v:#}");
    let said = |text: &str| text.lines().filter(|line| line.contains("mbiguous")).map(str::to_string).collect::<Vec<_>>();
    let all = fx.text(&["leaders", "--all"]);
    assert_eq!(
        said(&all),
        ["solo", "twin", "unseen"].map(|name| format!("Ambiguous short name '{name}'; use the full address.")),
        "--all says each ambiguous name once:\n{all}"
    );
    // The default text prints no short name, so it has none to warn about.
    let text = fx.text(&["leaders"]);
    assert!(said(&text).is_empty(), "{text}");
}

#[test]
#[serial(env)]
fn r_extra_lines_come_in_a_fixed_order() {
    let fx = Fx::new("order");
    let ws = fx.env.workspace("order");
    let socket = fx.server("order");
    let lead = || Fx::receiver(&fx.codex(&socket));
    for n in 0..9 {
        fx.team(&ws, &format!("team-{n}"), lead(), json!({}));
    }
    fx.team(&ws, "closed", lead(), json!({"agents": {"one": {"status": "stopped"}}}));
    let mut gone = lead();
    gone["pane_id"] = json!("%9999");
    fx.team(&ws, "stale", gone, json!({}));
    let temporary = fx.listing_tmp().join("scratch");
    std::fs::create_dir_all(&temporary).unwrap();
    fx.team(&temporary, "scratch", lead(), json!({}));
    let all = rows(&fx.json(&["leaders", "--all", "--json", "--search", "team-"]));
    fx.rename(&all[0], "twin");
    fx.rename(&all[1], "twin");

    let text = fx.text(&["leaders"]);
    // The leader of the team whose member is closed is one of the ten.
    let mut expected = workspace_lines(&ws, 10, &["closed", "team-0", "team-1", "team-2", "team-3", "team-4", "team-5", "team-6", "team-7", "team-8"]);
    expected.extend(
        [
            "hidden 1 stale entries; use --stale to view or --prune to clean",
            "hidden 1 temporary-workspace entries; use --all to view",
        ]
        .map(str::to_string),
    );
    assert_eq!(collapsed(&text), expected, "{text}");
    let v = fx.json(&["leaders", "--json"]);
    assert_eq!(rows(&v).len(), 10, "{v:#}");
    assert_eq!((&v["hidden_stale"], &v["hidden_temporary"]), (&json!(1), &json!(1)), "JSON counts what it hides: {v:#}");
    assert!(["total", "hint", "hidden_closed_teams"].iter().all(|key| v.get(*key).is_none()), "{v:#}");
}

// ---- 2. A leader pane left with an idle shell -----------------------------------------------------

/// Registers the leader of `pane` twice: once with `bash` as the command recorded at binding, once with none.
fn both_records(fx: &Fx, ws: &Path, team: &str, pane: &Pane, provider: &str) -> [String; 2] {
    ["bash", "none"].map(|recorded| {
        let mut receiver = Fx::receiver(pane);
        receiver["provider"] = json!(provider);
        receiver["pane_current_command"] = if recorded == "none" { Value::Null } else { json!(recorded) };
        let name = format!("{team}-{recorded}");
        fx.team(ws, &name, receiver, json!({}));
        name
    })
}

#[test]
#[serial(env)]
fn r_a_pane_left_with_an_idle_shell_is_provider_exited_and_kept() {
    let fx = Fx::new("idle");
    let ws = fx.env.workspace("idle");
    let socket = fx.server("idle");
    let mut teams = Vec::new();
    let mut shells = vec![
        ("sh", vec!["/bin/sh", "-i"]),
        ("bash", IDLE_BASH.to_vec()),
        // A login shell's argv[0] starts with a dash.
        ("login", vec!["/bin/bash", "-c", "exec -a -bash /bin/bash --noprofile --norc -i"]),
    ];
    if Path::new("/bin/zsh").exists() {
        shells.push(("zsh", vec!["/bin/zsh", "-f", "-i"]));
    }
    for (name, argv) in shells {
        let pane = fx.pane(&socket, &argv);
        wait("the login shell", || !ps("args=", pane.pid).contains("exec -a"));
        fx.wait_shell(&pane);
        teams.extend(both_records(&fx, &ws, name, &pane, "codex"));
    }
    // The field report: a wrapped program typed at a prompt has ended.
    let wrapper = fx.bin("pi");
    script(Path::new(&wrapper), "#!/bin/bash\n/usr/bin/true\n: > \"$0.done\"\n");
    let pane = fx.pane(&socket, IDLE_BASH);
    fx.type_line(&pane, &wrapper);
    wait("the wrapped program to end", || Path::new(&format!("{wrapper}.done")).exists() && ps("tpgid=", pane.pid) == pane.pid.to_string());
    teams.extend(both_records(&fx, &ws, "ended", &pane, "pi"));

    let all = fx.json(&["leaders", "--all", "--json"]);
    let wrong: Vec<_> = teams.iter().map(|team| (team, verdict(&all, team))).filter(|(_, got)| *got != exited()).collect();
    assert!(wrong.is_empty(), "only an idle shell is left, so each is STALE leader_provider_exited: {wrong:#?}");
    let default = fx.json(&["leaders", "--json"]);
    assert!(rows(&default).is_empty(), "{default:#}");
    // Not proven retirement: prune keeps it and gives the reason.
    let prune = fx.json(&["leaders", "--prune", "--dry-run", "--json"]);
    assert_eq!(prune["prune"]["candidates"], json!([]), "{prune:#}");
    let kept: Vec<_> = prune["prune"]["kept"].as_array().unwrap().iter().map(|item| item["reason"].clone()).collect();
    assert_eq!(kept, vec![json!("leader_provider_exited"); teams.len()], "{prune:#}");
}

#[test]
#[serial(env)]
fn g_a_shell_that_still_runs_something_is_live() {
    let fx = Fx::new("busy");
    let ws = fx.env.workspace("busy");
    let socket = fx.server("busy");
    let (wrapper, loops) = (fx.bin("wrapper"), fx.bin("loops"));
    script(Path::new(&wrapper), &format!("#!/bin/bash\n'{}' -u\nexit 0\n", fx.bin("codex")));
    script(Path::new(&loops), "#!/bin/bash\nwhile :; do read -r line; done\n");
    let mut teams = Vec::new();

    let wrapped = fx.pane(&socket, &["/bin/bash", &wrapper]);
    let child = |pid: u32| Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap().status.success();
    wait("the wrapped program", || child(wrapped.pid));
    teams.push(("a wrapped program", "wrapped", wrapped));

    let typed = fx.pane(&socket, IDLE_BASH);
    fx.type_line(&typed, &wrapper);
    wait("the typed program", || ps("tpgid=", typed.pid).parse::<u32>().is_ok_and(|group| group != typed.pid && child(group)));
    teams.push(("a wrapped program typed at a prompt", "typed", typed));

    teams.push(("a running shell script", "script", fx.pane(&socket, &["/bin/bash", &loops])));
    teams.push(("a running shell -c", "command", fx.pane(&socket, &["/bin/bash", "-c", "read -r line; :"])));

    let suspended = fx.pane(&socket, IDLE_BASH);
    fx.type_line(&suspended, "cat");
    wait("cat to run", || fx.shows(&suspended) == "cat");
    fx.tmux(&suspended.socket, &["send-keys", "-t", &suspended.id, "C-z"]);
    teams.push(("a suspended job", "suspended", suspended));

    let mut names = Vec::new();
    for (what, team, pane) in &teams {
        // The pane's command name alone looks like an exited program.
        fx.wait_shell(pane);
        names.extend(both_records(&fx, &ws, team, pane, "codex").map(|name| (*what, name)));
    }
    let all = fx.json(&["leaders", "--all", "--json"]);
    for (what, name) in &names {
        assert_eq!(verdict(&all, name), live(), "{what} ({name}) is not an idle shell: {all:#}");
    }
}

/// A pane at an idle prompt with a process whose image is named `antigravity` running in the background.
fn background_antigravity(fx: &Fx) -> Pane {
    let image = fx.bin("antigravity");
    std::fs::copy("/bin/cat", &image).unwrap();
    let pane = fx.pane(&fx.server("agy"), IDLE_BASH);
    fx.type_line(&pane, &format!("tail -f /dev/null | '{image}' &"));
    let running = || Command::new("pgrep").args(["-P", &pane.pid.to_string(), "-f", &image]).output().unwrap().status.success();
    wait("the antigravity process", running);
    fx.wait_shell(&pane);
    pane
}

#[test]
#[serial(env)]
fn g_an_agy_leader_whose_antigravity_process_still_runs_is_live() {
    let fx = Fx::new("agy");
    let ws = fx.env.workspace("agy");
    let pane = background_antigravity(&fx);
    let mut teams = both_records(&fx, &ws, "agy", &pane, "agy").to_vec();
    let mut receiver = Fx::receiver(&pane);
    receiver["provider"] = json!("agy");
    receiver["pane_current_command"] = json!("antigravity");
    fx.team(&ws, "agy-named", receiver, json!({}));
    teams.push("agy-named".into());
    let all = fx.json(&["leaders", "--all", "--json"]);
    for team in teams {
        assert_eq!(verdict(&all, &team), live(), "{team}: {all:#}");
    }
}

#[test]
#[serial(env)]
fn r_the_antigravity_exemption_is_only_for_agy_leaders() {
    let fx = Fx::new("notagy");
    let ws = fx.env.workspace("notagy");
    let pane = background_antigravity(&fx);
    let teams = both_records(&fx, &ws, "codex", &pane, "codex");
    let all = fx.json(&["leaders", "--all", "--json"]);
    for team in teams {
        assert_eq!(verdict(&all, &team), exited(), "a background job does not hold the terminal; {team}: {all:#}");
    }
}

#[test]
#[serial(env)]
fn r_an_unreadable_process_sample_never_makes_a_leader_stale() {
    let fx = Fx::new("nops");
    let ws = fx.env.workspace("nops");
    let socket = fx.server("nops");
    let calls = |team: &str| {
        let (dir, log) = fx.shim("ps", "exit 1");
        let v = fx.json_with(&["leaders", "--all", "--json", "--search", team], Some(&dir));
        (verdict(&v, team), std::fs::read_to_string(log).unwrap().lines().count())
    };
    fx.team(&ws, "busy", Fx::receiver(&fx.codex(&socket)), json!({}));
    let (_, unrelated) = calls("busy");
    std::fs::remove_dir_all(ws.join(".team")).unwrap();
    let pane = fx.pane(&socket, IDLE_BASH);
    fx.wait_shell(&pane);
    let [team, _] = both_records(&fx, &ws, "idle", &pane, "codex");
    let readable = fx.json(&["leaders", "--all", "--json"]);
    assert_eq!(verdict(&readable, &team), exited(), "with a readable sample the idle shell is found: {readable:#}");
    // Only a listing that reads processes through `ps` is blinded by this shim.
    let (got, sampled) = calls(&team);
    let expected = if sampled > unrelated { live() } else { exited() };
    assert_eq!(got, expected, "ps failed on {sampled} calls ({unrelated} without a shell pane)");
}

// ---- 3. Teams whose members are all closed --------------------------------------------------------

/// A member record. `pane` gives its pane id, pid and socket.
fn member(status: Value, pane: Option<&Pane>) -> Value {
    let mut row = json!({"provider": "fake"});
    if !status.is_null() {
        row["status"] = status;
    }
    if let Some(pane) = pane {
        row["pane_id"] = json!(pane.id);
        row["pane_pid"] = json!(pane.pid);
        row["tmux_endpoint"] = json!(pane.socket);
        row["tmux_socket"] = json!(pane.socket);
    }
    row
}

/// The same member, but its endpoint is recorded only on the team.
fn without_endpoint(mut row: Value) -> Value {
    for key in ["tmux_endpoint", "tmux_socket"] {
        row.as_object_mut().unwrap().remove(key);
    }
    row
}

fn endpoint(socket: &Path) -> Value {
    json!({"tmux_endpoint": socket, "tmux_socket": socket})
}

/// A socket file that no server listens on. Removed on drop.
struct DeadSocket(PathBuf);
impl DeadSocket {
    fn new() -> Self {
        let path = short_tmux_socket("m61-dead");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        Self(path)
    }
}
impl Drop for DeadSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Panes a member may record, all on one server except where named.
struct Panes {
    open: Pane,
    gone: Pane,
    dead: Pane,
    marked: Pane,
    reused: Pane,
    no_file: Pane,
    no_server: Pane,
    _dead_socket: DeadSocket,
}

fn panes(fx: &Fx, socket: &Path) -> Panes {
    let open = fx.codex(socket);
    let gone = Pane { id: "%9999".into(), ..open.clone() };
    let dead = fx.pane(socket, IDLE_BASH);
    fx.tmux(socket, &["set-option", "-p", "-t", &dead.id, "remain-on-exit", "on"]);
    fx.type_line(&dead, "exit");
    wait("the pane to die", || fx.tmux(socket, &["display-message", "-p", "-t", &dead.id, "#{pane_dead}"]) == "1");
    // The launcher marks a pane whose provider has ended and leaves a shell in it.
    let marked = fx.pane(socket, IDLE_BASH);
    fx.tmux(socket, &["set-option", "-p", "-t", &marked.id, "@team-agent-provider-exit-status", "0"]);
    let reused = Pane { pid: open.pid + 1, ..open.clone() };
    let dead_socket = DeadSocket::new();
    Panes {
        no_file: Pane { socket: fx.env.root().join("missing.sock"), ..open.clone() },
        no_server: Pane { socket: dead_socket.0.clone(), ..open.clone() },
        open, gone, dead, marked, reused,
        _dead_socket: dead_socket,
    }
}

/// Teams whose every member is closed.
fn closed_teams(p: &Panes) -> Vec<(&'static str, Value)> {
    let m = |status: &str, pane: Option<&Pane>| member(json!(status), pane);
    let one = |row: Value| json!({"agents": {"one": row}});
    let on_team = |socket: &Path, row: Value| {
        let mut team = endpoint(socket);
        team["agents"] = json!({"one": without_endpoint(row)});
        team
    };
    let mut own_endpoint = endpoint(&p.open.socket);
    own_endpoint["agents"] = json!({"one": m("running", Some(&p.no_file))});
    vec![
        ("stopped", json!({"agents": {"one": m("stopped", None), "two": m("stopped", None)}})),
        ("removed", one(m("removed", None))),
        ("dead-status", one(m("dead", None))),
        ("terminated", one(m("terminated", None))),
        ("stopped-gone", one(m("stopped", Some(&p.gone)))),
        ("running-gone", one(m("running", Some(&p.gone)))),
        ("failed-gone", one(m("failed", Some(&p.gone)))),
        ("nostatus-gone", one(member(Value::Null, Some(&p.gone)))),
        ("pane-dead", one(m("running", Some(&p.dead)))),
        ("pane-marked", one(m("running", Some(&p.marked)))),
        ("stopped-marked", one(m("stopped", Some(&p.marked)))),
        ("no-socket-file", one(m("running", Some(&p.no_file)))),
        ("no-server", one(m("running", Some(&p.no_server)))),
        ("team-endpoint", on_team(&p.open.socket, m("running", Some(&p.gone)))),
        // The member's own endpoint wins over the team's, where the same pane id is alive.
        ("own-endpoint", own_endpoint),
        ("mixed", json!({"agents": {"one": m("stopped", None), "two": m("running", Some(&p.gone))}})),
    ]
}

/// Teams with no member, or with one that is open or cannot be proven closed.
fn open_teams(p: &Panes) -> Vec<(&'static str, Value)> {
    let m = |status: &str, pane: Option<&Pane>| member(json!(status), pane);
    let one = |row: Value| json!({"agents": {"one": row}});
    let mut own_endpoint = endpoint(&p.no_file.socket);
    own_endpoint["agents"] = json!({"one": m("running", Some(&p.open))});
    vec![
        ("no-members", json!({"agents": {}})),
        ("one-of-two", json!({"agents": {"one": m("stopped", None), "two": m("running", Some(&p.open))}})),
        ("starting", one(m("starting", None))),
        ("starting-gone", one(m("starting", Some(&p.gone)))),
        ("stopped-pane-open", one(m("stopped", Some(&p.open)))),
        ("running-no-pane", one(m("running", None))),
        ("failed-no-pane", one(m("failed", None))),
        ("failed-pane-open", one(m("failed", Some(&p.open)))),
        ("nostatus-no-pane", one(member(Value::Null, None))),
        ("no-endpoint", one(without_endpoint(m("running", Some(&p.gone))))),
        ("reused-pane-id", one(m("running", Some(&p.reused)))),
        ("own-endpoint", own_endpoint),
    ]
}

/// Leads every given team from its own live pane.
fn lead(fx: &Fx, ws: &Path, socket: &Path, teams: Vec<(&'static str, Value)>) -> Vec<&'static str> {
    teams.into_iter().map(|(team, record)| {
        fx.team(ws, team, Fx::receiver(&fx.codex(socket)), record);
        team
    }).collect()
}

#[test]
#[serial(env)]
fn r_a_team_whose_members_are_all_closed_is_listed_like_any_other() {
    let fx = Fx::new("closed");
    let ws = fx.env.workspace("closed");
    let socket = fx.server("closed");
    let p = panes(&fx, &socket);
    let teams = lead(&fx, &ws, &socket, closed_teams(&p));
    let n = teams.len();
    // One at a time: the JSON of all of them may be over the output limit.
    let mut wrong = Vec::new();
    for &team in &teams {
        let found = fx.json(&["leaders", "--search", team, "--json"]);
        if row(&found, team).is_none_or(|row| row["status"] != "LIVE") {
            wrong.push(format!("{team} is not listed"));
        }
        if found.get("hidden_closed_teams").is_some() {
            wrong.push(format!("{team}: hidden_closed_teams={}", found["hidden_closed_teams"]));
        }
        // A search also finds the teams whose key contains this one.
        let mut hits: Vec<&str> = teams.iter().copied().filter(|key| key.contains(team)).collect();
        hits.sort_unstable();
        let text = fx.text(&["leaders", "--search", team]);
        if collapsed(&text) != workspace_lines(&ws, n, &hits) {
            wrong.push(format!("{team}: text is\n{text}"));
        }
    }
    let ws_s = ws.display().to_string();
    for args in [vec!["leaders"], vec!["leaders", "--workspace", &ws_s]] {
        let mut every = teams.clone();
        every.sort_unstable();
        let text = fx.text(&args);
        if collapsed(&text) != workspace_lines(&ws, n, &every) {
            wrong.push(format!("{args:?}: text is\n{text}"));
        }
    }
    assert!(wrong.is_empty(), "a live leader is listed whatever its members are:\n{}", wrong.join("\n"));
}

#[test]
#[serial(env)]
fn g_a_team_that_may_still_have_an_open_member_is_listed() {
    let fx = Fx::new("open");
    let ws = fx.env.workspace("open");
    let socket = fx.server("open");
    let p = panes(&fx, &socket);
    for team in lead(&fx, &ws, &socket, open_teams(&p)) {
        let found = fx.json(&["leaders", "--search", team, "--json"]);
        assert_eq!(verdict(&found, team), live(), "{team}: {found:#}");
        assert!(found.get("hidden_closed_teams").is_none(), "{team}: nothing is hidden: {found:#}");
    }
}

#[test]
#[serial(env)]
fn r_a_listing_never_asks_the_server_of_a_member() {
    let fx = Fx::new("unasked");
    let ws = fx.env.workspace("unasked");
    let (leaders, members) = (fx.server("leaders"), fx.server("members"));
    let seat = fx.codex(&members);
    let gone = Pane { id: "%9999".into(), ..seat.clone() };
    for (team, pane) in [("open", &seat), ("closed", &gone)] {
        fx.team(&ws, team, Fx::receiver(&fx.codex(&leaders)), json!({"agents": {"one": member(json!("running"), Some(pane))}}));
    }
    let (dir, log) = fx.shim("tmux", &format!("exec '{}' \"$@\"", fx.tmux.display()));
    let v = fx.json_with(&["leaders", "--json"], Some(&dir));
    assert_eq!((verdict(&v, "open"), rows(&v).len()), (live(), 2), "{v:#}");
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(calls.contains(leaders.to_str().unwrap()), "fixture: the listing used the shim: {calls:?}");
    assert!(!calls.contains(members.to_str().unwrap()), "a member's server was asked: {calls}");
}

#[test]
#[serial(env)]
fn g_listing_a_closed_team_changes_no_other_command_and_no_file() {
    let fx = Fx::new("kept");
    let ws = fx.env.workspace("kept");
    let socket = fx.server("kept");
    let p = panes(&fx, &socket);
    let teams = lead(&fx, &ws, &socket, closed_teams(&p));
    let files = || {
        let registry = std::fs::read_dir(fx.home.join(".team-agent/leaders")).unwrap().map(|entry| entry.unwrap().path());
        let mut files: Vec<_> = registry.chain([ws.join(".team/runtime/state.json")]).map(|path| (std::fs::read(&path).unwrap(), path)).collect();
        files.sort();
        files
    };
    let before = files();
    fx.text(&["leaders"]);
    fx.text(&["leaders", "--all"]);
    let stale = fx.json(&["leaders", "--stale", "--json"]);
    let prune = fx.json(&["leaders", "--prune", "--dry-run", "--json"]);
    for team in &teams {
        let all = fx.json(&["leaders", "--all", "--json", "--search", team]);
        assert_eq!(verdict(&all, team), live(), "{team}: --all lists it LIVE: {all:#}");
        assert!(all.get("hidden_closed_teams").is_none(), "--all hides nothing: {all:#}");
        assert!(row(&stale, team).is_none(), "{team}: --stale omits it: {stale:#}");
        let kept = prune["prune"]["kept"].as_array().unwrap().iter().find(|item| item["team_key"] == **team);
        assert_eq!(kept.map(|item| &item["reason"]), Some(&json!("LIVE")), "{team}: prune keeps it: {prune:#}");
    }
    assert_eq!(files(), before, "listing writes no registry or state file");
    let to = address(&row(&fx.json(&["leaders", "--all", "--json", "--search", "stopped"]), "stopped").unwrap());
    let sent = fx.cli(&ws, &["send", &to, "scope control", "--mailbox", "--json"], None);
    assert!(sent.status.success(), "its live leader can still be sent to: {sent:?}");
}

#[test]
#[serial(env)]
fn g_one_listing_asks_each_tmux_server_once() {
    let fx = Fx::new("once");
    let ws = fx.env.workspace("once");
    let socket = fx.server("once");
    let p = panes(&fx, &socket);
    lead(&fx, &ws, &socket, open_teams(&p));
    let (dir, log) = fx.shim("tmux", &format!("exec '{}' \"$@\"", fx.tmux.display()));
    fx.json_with(&["leaders", "--json"], Some(&dir));
    let calls = std::fs::read_to_string(log).unwrap();
    let calls: Vec<&str> = calls.lines().filter(|call| call.contains(socket.to_str().unwrap())).collect();
    assert!(!calls.is_empty(), "fixture: the listing used the shim");
    assert_eq!(calls.iter().collect::<BTreeSet<_>>().len(), calls.len(), "a repeated probe of one server: {calls:#?}");
}

// ---- 4. Who owns a sibling team at start ----------------------------------------------------------

/// Leader A starts team beta on the roster folder of `research`, whose one captured member is stopped and whose
/// leader is B, in a pane running `argv`. Returns the owner that the refusal names, and research's own verdict.
fn sibling_owner(tag: &str, argv: impl Fn(&Fx) -> Vec<String>) -> (Value, (String, String)) {
    let env = HermeticTestEnv::for_subprocess_with_leader(&format!("m61-{tag}"));
    let ws = env.workspace(tag);
    // The fixture caller's commands use the workspace as HOME.
    let fx = Fx::with(env, ws.clone());
    let roster = ws.join(".team/current");
    std::fs::create_dir_all(roster.join("agents")).unwrap();
    std::fs::write(roster.join("TEAM.md"), "---\nname: current\n---\nTeam.\n").unwrap();
    std::fs::write(roster.join("agents/alpha.md"), "---\nname: alpha\nrole: alpha\nprovider: claude\nmodel: claude-haiku-5-5\n---\nWork.\n").unwrap();
    let argv = argv(&fx);
    let pane = fx.pane(&fx.server(tag), &argv.iter().map(String::as_str).collect::<Vec<_>>());
    if argv[0] == "/bin/bash" {
        fx.wait_shell(&pane);
    }
    let mut receiver = Fx::receiver(&pane);
    receiver["pane_current_command"] = json!("bash");
    let owner = json!({"pane_id": pane.id, "leader_session_uuid": receiver["leader_session_uuid"], "tmux_socket": pane.socket,
        "provider": "codex", "owner_epoch": 1});
    fx.team(&ws, "research", receiver, json!({
        "team_id": "research", "team_dir": roster, "session_name": "team-x-research", "team_owner": owner,
        "agents": {"alpha": {"owner_team_id": "research", "status": "stopped", "provider": "claude",
                             "session_id": "11111111-2222-4333-8444-555555555555"}}
    }));
    let run = |args: &[&str]| -> Value {
        let out = fx.env.worker_command(env!("CARGO_BIN_EXE_team-agent"), &ws).args(args).arg("--workspace").arg(&ws).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"))
    };
    let listed = verdict(&run(&["leaders", "--all", "--json"]), "research");
    let receipt = run(&["start", "--from", ".team/current", "--team", "beta", "--dry-run", "--json"]);
    assert_eq!(receipt["reason"], "roster_shared_with_captured_sibling", "fixture: {receipt:#}");
    (receipt["siblings"][0]["owner"].clone(), listed)
}

#[test]
#[serial(env)]
fn g_a_team_with_only_closed_members_still_belongs_to_its_live_leader() {
    let got = sibling_owner("sibling-live", |fx| vec![fx.bin("codex"), "-u".into()]);
    assert_eq!(got, (json!("another_live_leader"), live()));
}

#[test]
#[serial(env)]
fn r_a_leader_that_left_an_idle_shell_no_longer_owns_the_sibling_team() {
    let got = sibling_owner("sibling-idle", |_| IDLE_BASH.iter().map(|s| s.to_string()).collect());
    assert_eq!(got, (json!("none"), exited()));
}
