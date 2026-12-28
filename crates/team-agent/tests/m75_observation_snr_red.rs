// r6-hermetic-static-guard: real-machine isolation. Every case runs the real CLI inside HermeticTestEnv, with
// a private HOME, TMUX_TMPDIR and registry. Every leader and member is a /bin/cat on the fixture's own tmux
// servers, and TEAM_AGENT_WORKSPACE is never inherited. No model is called.
//! M75: `leaders` and `locate` print a complete answer or none.
//!
//! - More than 8192 bytes of standard output is refused, for text and JSON alike, with counts by status and
//!   reason and the command that narrows the list. Exactly 8192 bytes is printed. No flag lifts the limit.
//! - A live leader is one row, whatever number of teams it leads. A stale registration is always its own row.
//! - `--search` also finds a leader by its whole pane id, provider or session id.
//! - `locate` lists live endpoints and faults. What was stopped on purpose is counted, and `--all` lists it.
//!
//! `r_*` cases are RED before the change; `g_*` cases are guards that are green before and after it.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};

use hermetic_guard::{fixture_tmux_binary, short_tmux_socket, HermeticTestEnv};

const LIMIT: usize = 8192;
/// A refusal stays this short however many entries it counts.
const REFUSAL: usize = 2048;
const ROW_FIELDS: [&str; 10] = [
    "pane_id",
    "provider",
    "provider_attribution",
    "pane_current_command",
    "leader_session_uuid",
    "tmux_endpoint",
    "workspace",
    "team_key",
    "status",
    "send_hint",
];

fn next() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

fn hex(s: &str, bytes: usize) -> String {
    Sha256::digest(s.as_bytes())[..bytes]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Exactly `bytes` bytes of two-byte letters, so that a limit counted in characters is half as strict.
fn wide(bytes: usize) -> String {
    format!("{}{}", "é".repeat(bytes / 2), "x".repeat(bytes % 2))
}

fn too_large(n: usize) -> String {
    format!("Output too large: {n} entries, over the 8192-byte limit. Nothing is listed.")
}

#[derive(Clone)]
struct Pane {
    socket: PathBuf,
    session: String,
    id: String,
    pid: u32,
}

impl Pane {
    fn gone(&self) -> Self {
        Self {
            id: "%9999".into(),
            ..self.clone()
        }
    }
    fn terminal(&self) -> String {
        format!(
            "{}:{}",
            self.socket.file_name().unwrap().to_str().unwrap(),
            self.id
        )
    }
}

struct Fx {
    env: HermeticTestEnv,
    tmux: PathBuf,
    /// A directory with no team, where the commands run.
    outside: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(&format!("m75-{tag}"));
        std::fs::create_dir_all(env.root().join("bin")).unwrap();
        std::fs::create_dir_all(env.home().join(".team-agent/leaders")).unwrap();
        std::os::unix::fs::symlink("/bin/cat", env.root().join("bin/codex")).unwrap();
        let outside = env.workspace("outside");
        Self {
            env,
            tmux: fixture_tmux_binary(),
            outside,
        }
    }

    fn tmux(&self, socket: &Path, args: &[&str]) -> String {
        let out = Command::new(&self.tmux)
            .arg("-S")
            .arg(socket)
            .args(["-f", "/dev/null"])
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .expect("run fixture tmux");
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn server(&self, tag: &str) -> PathBuf {
        let socket = short_tmux_socket(&format!("m75-{tag}"));
        self.tmux(
            &socket,
            &["new-session", "-d", "-s", "keep", "sleep", "900"],
        );
        self.env.register_owned_tmux_socket(&socket);
        socket
    }

    /// A live pane that runs `codex`.
    fn pane(&self, socket: &Path) -> Pane {
        let session = format!("pane-{}", next());
        let (root, codex) = (
            self.env.root().display().to_string(),
            self.env.root().join("bin/codex").display().to_string(),
        );
        let made = self.tmux(
            socket,
            &[
                "new-session",
                "-d",
                "-s",
                &session,
                "-c",
                &root,
                "-P",
                "-F",
                "#{pane_id} #{pane_pid}",
                &codex,
                "-u",
            ],
        );
        let (id, pid) = made.split_once(' ').expect("pane id and pid");
        let pid = pid.parse().unwrap();
        self.env.register_owned_pid(pid);
        Pane {
            socket: socket.to_path_buf(),
            session,
            id: id.to_string(),
            pid,
        }
    }

    fn receiver(pane: &Pane) -> Value {
        json!({
            "mode": "direct_tmux", "status": "attached", "provider": "codex", "pane_id": pane.id,
            "session_name": pane.session, "pane_pid": pane.pid, "leader_session_uuid": hex(&pane.session, 16),
            "tmux_socket": pane.socket, "owner_epoch": 1, "attached_at": "2026-12-28T00:00:00Z",
            "discovery": "claim_leader"
        })
    }

    /// Records `team` in the workspace state. The first team recorded is the active one.
    /// `extra` is merged into the team record.
    fn state(&self, ws: &Path, team: &str, receiver: Value, extra: Value) {
        let mut state =
            read_state(ws).unwrap_or_else(|| json!({"active_team_key": team, "teams": {}}));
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

    fn register(&self, ws: &Path, team: &str, epoch: u64) {
        let hash = hex(&ws.display().to_string(), 6);
        let short = ws.file_name().unwrap().to_str().unwrap();
        let entry = json!({
            "schema_version": 1, "delivery_name": team, "qualified_name": format!("{short}/{team}"),
            "stable_qualified_name": format!("{hash}/{team}"), "aliases": [], "workspace": ws,
            "workspace_hash": hash, "workspace_short": short, "team_key": team, "transport_kind": "direct_tmux",
            "channel": {"pane_id": "%1"}, "owner_epoch": epoch, "attached_at": "2026-12-28T00:00:00Z",
            "updated_at": "2026-12-28T00:00:00Z", "source": "claim-leader", "status": "attached"
        });
        std::fs::write(
            self.registry().join(format!("{hash}__{team}.json")),
            serde_json::to_vec_pretty(&entry).unwrap(),
        )
        .unwrap();
    }

    /// Records `team` led by `pane` and registers it on the host.
    fn team(&self, ws: &Path, team: &str, pane: &Pane) {
        self.state(ws, team, Self::receiver(pane), json!({}));
        self.register(ws, team, 1);
    }

    /// Registers `n` teams of one deleted workspace, whose path has `path` bytes more than it needs.
    fn deleted(&self, n: usize, path: usize) -> PathBuf {
        let ws = self
            .env
            .root()
            .join(format!("deleted-{}{}", next(), wide(path)));
        for k in 0..n {
            self.register(&ws, &format!("left-{k:03}"), 1);
        }
        ws
    }

    fn registry(&self) -> PathBuf {
        self.env.home().join(".team-agent/leaders")
    }

    /// Every registration file and its bytes.
    fn files(&self) -> BTreeSet<(PathBuf, Vec<u8>)> {
        std::fs::read_dir(self.registry())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
            .collect()
    }

    /// Fixture workspaces live under the system temp dir, which the default view hides, so commands get a
    /// private TMPDIR.
    fn cli(&self, args: &[&str]) -> Output {
        // `run_cli_env` finds this same binary at run time; naming it here links this file to it in the static graph.
        let _ = env!("CARGO_BIN_EXE_team-agent");
        let tmp = self.listing_tmp().display().to_string();
        self.env
            .run_cli_env(&self.outside, args, &[("TMPDIR", tmp.as_str())])
    }

    fn listing_tmp(&self) -> PathBuf {
        let dir = self.env.root().join("listing-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[track_caller]
    fn text(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert!(out.status.success(), "{args:?} exits 0: {out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .trim_end()
            .to_string()
    }

    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        let out = self.cli(args);
        assert!(out.status.success(), "{args:?} exits 0: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"))
    }

    /// Requires that `args` is refused as too long, in one line of JSON that lists nothing.
    #[track_caller]
    fn refused_json(&self, args: &[&str]) -> Value {
        let body = self.refused(args);
        assert_eq!(body.lines().count(), 1, "{args:?}: one line: {body}");
        let v: Value =
            serde_json::from_str(&body).unwrap_or_else(|e| panic!("{args:?}: {e}: {body}"));
        assert_eq!(
            (&v["ok"], &v["reason"], &v["limit_bytes"]),
            (&json!(false), &json!("output_too_large"), &json!(LIMIT)),
            "{args:?}: {v:#}"
        );
        let count = v["match_count"].as_u64().unwrap() as usize;
        assert_eq!(v["error"], json!(too_large(count)), "{args:?}: {v:#}");
        for list in [
            "leaders",
            "prune",
            "endpoints",
            "unavailable",
            "shared_rosters",
        ] {
            assert!(
                v.get(list).is_none(),
                "{args:?}: a refusal has no {list:?}, not even an empty one: {v:#}"
            );
        }
        v
    }

    #[track_caller]
    fn refused_text(&self, args: &[&str]) -> Vec<String> {
        self.refused(args)
            .trim_end()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[track_caller]
    fn refused(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        let body = String::from_utf8(out.stdout).unwrap();
        let start: String = body.chars().take(400).collect();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?} is refused; it printed {} bytes: {start}",
            body.len()
        );
        assert!(
            !body.trim().is_empty(),
            "{args:?}: the refusal is printed on standard output: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            body.len() <= REFUSAL,
            "{args:?}: the refusal takes {} bytes: {start}",
            body.len()
        );
        let root = self.env.root().to_str().unwrap();
        assert!(
            !["deleted-", "LEFT-", root]
                .iter()
                .any(|text| body.contains(text)),
            "{args:?}: a refusal repeats no path or query: {body}"
        );
        body
    }

    /// Finds the padding at which `args` prints exactly the limit, one byte of padding being one byte of output.
    /// Requires that one byte less and the limit itself are printed whole, and that one byte more is refused.
    #[track_caller]
    fn limit(&self, args: &[&str], pad: &dyn Fn(&str)) {
        let size = |bytes: usize| {
            pad(&wide(bytes));
            let out = self.cli(args);
            (out.status.code(), out.stdout)
        };
        let base = size(2).1.len();
        assert!(
            base < LIMIT,
            "fixture: {args:?} already prints {base} bytes"
        );
        for total in [LIMIT - 1, LIMIT] {
            let (code, body) = size(2 + total - base);
            assert_eq!(
                (code, body.len()),
                (Some(0), total),
                "{args:?}: {total} bytes are printed"
            );
            let text = String::from_utf8(body).unwrap();
            assert!(
                text.contains(&wide(2 + total - base)),
                "{args:?}: printed whole"
            );
            assert!(
                text.chars().count() < LIMIT * 3 / 4,
                "fixture: the text is multibyte"
            );
        }
        size(2 + LIMIT + 1 - base);
        let body = self.refused(args);
        assert!(!body.contains(&wide(64)), "{args:?}: {body}");
    }
}

fn read_state(ws: &Path) -> Option<Value> {
    std::fs::read(ws.join(".team/runtime/state.json"))
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

fn write_state(ws: &Path, state: &Value) {
    let path = ws.join(".team/runtime/state.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec_pretty(state).unwrap()).unwrap();
}

fn rows(v: &Value) -> Vec<Value> {
    v["leaders"]
        .as_array()
        .unwrap_or_else(|| panic!("no list: {v:#}"))
        .clone()
}

/// (workspace, team_key, team_keys) of every row with `status`.
fn listed(v: &Value, status: &str) -> BTreeSet<(String, String, String)> {
    let text = |value: &Value| value.as_str().unwrap().to_string();
    rows(v)
        .iter()
        .filter(|row| row["status"] == status)
        .map(|row| {
            (
                text(&row["workspace"]),
                text(&row["team_key"]),
                row.get("team_keys").map_or("-".into(), Value::to_string),
            )
        })
        .collect()
}

fn set<const N: usize>(items: [(&Path, &str, &str); N]) -> BTreeSet<(String, String, String)> {
    items
        .iter()
        .map(|(ws, team, teams)| {
            (
                ws.display().to_string(),
                team.to_string(),
                teams.to_string(),
            )
        })
        .collect()
}

// ---- 1. The limit ---------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_leaders_json_is_printed_up_to_8192_bytes_and_refused_above() {
    let fx = Fx::new("json-limit");
    let ws = fx.env.workspace("limit");
    let pane = fx.pane(&fx.server("limit"));
    fx.team(&ws, "crew", &pane);
    let pad = |text: &str| {
        let mut receiver = Fx::receiver(&pane);
        receiver["provider_attribution"] = json!(text);
        fx.state(&ws, "crew", receiver, json!({}));
    };
    for args in [&["leaders", "--json"][..], &["leaders", "--all", "--json"]] {
        fx.limit(args, &pad);
        let v = fx.refused_json(args);
        assert_eq!(
            (&v["match_count"], &v["counts"]),
            (&json!(1), &json!({"LIVE": 1})),
            "{v:#}"
        );
    }
    // The text of the same leader is short: each format is measured by itself.
    assert_eq!(fx.text(&["leaders"]), ws.display().to_string());
}

#[test]
#[serial(env)]
fn r_leaders_text_is_printed_up_to_8192_bytes_and_refused_above() {
    let fx = Fx::new("text-limit");
    for _ in 0..19 {
        fx.deleted(1, 200);
    }
    // The last registration, whose path is padded in two components of at most 200 bytes.
    let pad = |text: &str| {
        for entry in fx.files() {
            if String::from_utf8(entry.1)
                .unwrap()
                .contains("\"team_key\": \"padded\"")
            {
                std::fs::remove_file(entry.0).unwrap();
            }
        }
        fx.register(&fx.env.root().join(text), "padded", 1);
    };
    // Bring the text just under the limit with whole registrations first.
    while fx.text(&["leaders", "--stale"]).len() < LIMIT - 600 {
        fx.deleted(1, 60);
    }
    fx.limit(&["leaders", "--stale"], &pad);
    // Shorter text is printed although the JSON of the same rows is over the limit.
    pad(&wide(2));
    assert!(fx.text(&["leaders", "--stale"]).len() <= LIMIT);
    fx.refused_json(&["leaders", "--stale", "--json"]);
}

// ---- 2. The refusal -------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_every_long_view_is_refused_with_counts_and_a_way_to_narrow_it() {
    let fx = Fx::new("views");
    let socket = fx.server("views");
    fx.deleted(40, 200);
    let ws = fx.env.workspace("views");
    let live = fx.pane(&socket);
    fx.team(&ws, "live", &live);
    for team in ["dead-a", "dead-b"] {
        fx.team(&ws, team, &live.gone());
    }
    // The reason is counted by the part before its first colon.
    for (team, epoch) in [("old-a", 7), ("old-b", 8)] {
        fx.state(&ws, team, Fx::receiver(&live), json!({}));
        fx.register(&ws, team, epoch);
    }
    // One workspace alone can be too long as well.
    let crowd = fx.env.workspace("crowd").join(wide(200));
    write_state(&crowd, &json!({"teams": {}}));
    for n in 0..41 {
        fx.register(&crowd, &format!("crowd-{n:03}"), 1);
    }
    let before = fx.files();
    let stale = json!({"team_key_not_found": 41, "workspace_removed": 40, "leader_pane_dead": 2, "owner_epoch_mismatch": 2});
    let stale_line = "STALE: 85 (team_key_not_found: 41, workspace_removed: 40, leader_pane_dead: 2, owner_epoch_mismatch: 2)";
    let action = |flag: &str| {
        format!("Narrow with team-agent leaders {flag} --search TEXT, or add --workspace PATH.")
    };
    let only = |reason: &str, n: usize| {
        (
            json!({"STALE": n}),
            json!({"STALE": {reason: n}}),
            vec![format!("STALE: {n} ({reason}: {n})")],
        )
    };
    for (args, n, (counts, reasons, lines), action) in [
        (
            vec!["leaders", "--all"],
            86,
            (
                json!({"LIVE": 1, "STALE": 85}),
                json!({"STALE": stale}),
                vec!["LIVE: 1".into(), stale_line.into()],
            ),
            action("--all"),
        ),
        (
            vec!["leaders", "--stale"],
            85,
            (
                json!({"STALE": 85}),
                json!({"STALE": stale}),
                vec![stale_line.into()],
            ),
            action("--stale"),
        ),
        (
            vec!["leaders", "--all", "--search", "LEFT-"],
            40,
            only("workspace_removed", 40),
            action("--all"),
        ),
        (
            vec!["leaders", "--stale", "--workspace", crowd.to_str().unwrap()],
            41,
            only("team_key_not_found", 41),
            action("--stale"),
        ),
    ] {
        let v = fx.refused_json(&[&args[..], &["--json"]].concat());
        assert_eq!(v["schema"], "team-agent.leaders.v2", "{args:?}: {v:#}");
        assert_eq!(
            (&v["match_count"], &v["counts"], &v["reasons"], &v["action"]),
            (&json!(n), &counts, &reasons, &json!(action)),
            "{args:?}: {v:#}"
        );
        assert!(
            v.get("hidden_stale").is_none() && v.get("hidden_temporary").is_none(),
            "{args:?} hides nothing: {v:#}"
        );
        let expected: Vec<_> = [vec![too_large(n)], lines, vec![action]].concat();
        assert_eq!(fx.refused_text(&args), expected, "{args:?}");
    }
    // Narrowed as the refusal says, the list is printed.
    assert_eq!(
        rows(&fx.json(&["leaders", "--all", "--search", "left-007", "--json"])).len(),
        1
    );
    assert_eq!(
        rows(&fx.json(&["leaders", "--json"])).len(),
        1,
        "the default view is short enough"
    );
    assert_eq!(fx.files(), before, "a listing changes no registration");
}

#[test]
#[serial(env)]
fn r_the_default_view_is_refused_with_what_it_hides() {
    let fx = Fx::new("default");
    let socket = fx.server("default");
    let ws = fx.env.workspace("default").join(wide(200)).join(wide(200));
    std::fs::create_dir_all(&ws).unwrap();
    let teams: Vec<_> = (0..12)
        .map(|n| format!("team-{n:02}-{}", "t".repeat(100)))
        .collect();
    for team in &teams {
        fx.team(&ws, team, &fx.pane(&socket));
    }
    fx.deleted(3, 0);
    let scratch = fx.listing_tmp().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    fx.team(&scratch, "scratch", &fx.pane(&socket));
    let action = "Narrow with team-agent leaders --search TEXT, or add --workspace PATH.";
    let v = fx.refused_json(&["leaders", "--json"]);
    assert_eq!(
        (&v["match_count"], &v["counts"], &v["action"]),
        (&json!(12), &json!({"LIVE": 12}), &json!(action)),
        "{v:#}"
    );
    assert_eq!(
        (&v["hidden_stale"], &v["hidden_temporary"]),
        (&json!(3), &json!(1)),
        "{v:#}"
    );
    assert_eq!(
        fx.refused_text(&["leaders"]),
        [
            too_large(12).as_str(),
            "LIVE: 12",
            "hidden 3 stale entries; use --stale to view or --prune to clean",
            "hidden 1 temporary-workspace entries; use --all to view",
            action,
        ]
    );
    let found = fx.json(&["leaders", "--search", "team-07", "--json"]);
    assert_eq!(
        listed(&found, "LIVE"),
        set([(&ws, &teams[7], "-")]),
        "{found:#}"
    );
}

// ---- 3. One row per leader ------------------------------------------------------------------------

/// One conversation leads `zeta`, `alpha` and `crew` here and `alpha` in a second workspace; another leads `solo`.
/// A dead pane is registered for two teams.
fn grouped(fx: &Fx) -> (PathBuf, PathBuf, Pane, Pane) {
    let socket = fx.server("group");
    let (ws, second) = (fx.env.workspace("first"), fx.env.workspace("second"));
    let (one, two) = (fx.pane(&socket), fx.pane(&socket));
    for team in ["crew", "zeta", "alpha"] {
        fx.team(&ws, team, &one);
    }
    fx.team(&second, "alpha", &one);
    fx.team(&ws, "solo", &two);
    for team in ["dead-a", "dead-b"] {
        fx.team(&ws, team, &one.gone());
    }
    (ws, second, one, two)
}

#[test]
#[serial(env)]
fn r_one_live_conversation_is_one_row_that_names_its_teams() {
    let fx = Fx::new("group");
    let (ws, second, one, two) = grouped(&fx);
    let ws_s = ws.to_str().unwrap();
    let live = |rep: &str| {
        set([
            (&ws, rep, r#"["alpha","crew","zeta"]"#),
            (&ws, "solo", "-"),
            (&second, "alpha", "-"),
        ])
    };
    let dead = set([(&ws, "dead-a", "-"), (&ws, "dead-b", "-")]);

    let all = fx.json(&["leaders", "--all", "--json"]);
    assert_eq!(
        (all["schema"].as_str(), rows(&all).len()),
        (Some("team-agent.leaders.v2"), 5),
        "{all:#}"
    );
    assert_eq!(
        (listed(&all, "LIVE"), listed(&all, "STALE")),
        (live("crew"), dead),
        "the active team stands for the leader; stale rows are never joined: {all:#}"
    );
    assert!(
        all.get("hidden_stale").is_none(),
        "--all hides nothing: {all:#}"
    );
    // The short name `alpha` reaches two registrations, one of them inside the first leader's row.
    assert_eq!(all["ambiguous_names"], json!(["alpha"]), "{all:#}");
    for row in rows(&all) {
        let mut fields = BTreeSet::from(ROW_FIELDS);
        fields.extend((row["status"] == "STALE").then_some("stale_reason"));
        fields.extend((row["team_key"] == "crew").then_some("team_keys"));
        assert_eq!(
            row.as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            fields,
            "{row:#}"
        );
        if row["team_key"] == "crew" {
            assert_eq!(
                row["send_hint"],
                json!(format!("team-agent send '{ws_s}::crew/leader' 'message'")),
                "{row:#}"
            );
        }
    }

    let default = fx.json(&["leaders", "--json"]);
    assert_eq!(
        (listed(&default, "LIVE"), rows(&default).len()),
        (live("crew"), 3),
        "{default:#}"
    );
    assert_eq!(default["hidden_stale"], json!(2), "{default:#}");
    assert!(
        default.get("hidden_temporary").is_none(),
        "a count of zero is left out: {default:#}"
    );
    let scoped = fx.json(&["leaders", "--workspace", second.to_str().unwrap(), "--json"]);
    assert_eq!(
        listed(&scoped, "LIVE"),
        set([(&second, "alpha", "-")]),
        "{scoped:#}"
    );

    let text = fx.text(&["leaders", "--all"]);
    let lines: BTreeSet<&str> = text.lines().skip(1).collect();
    let expected = [
        format!("LIVE\t{}\t{ws_s}::crew/leader\t+2 teams", one.terminal()),
        format!(
            "LIVE\t{}\t{}::alpha/leader",
            one.terminal(),
            second.display()
        ),
        format!("LIVE\t{}\t{ws_s}::solo/leader", two.terminal()),
        format!("STALE\t{}\t{ws_s}::dead-a/leader", one.gone().terminal()),
        format!("STALE\t{}\t{ws_s}::dead-b/leader", one.gone().terminal()),
        "Ambiguous short name 'alpha'; use the full address.".to_string(),
    ];
    assert_eq!(
        text.lines().next(),
        Some("status\tterminal\taddress"),
        "{text}"
    );
    assert_eq!(
        lines,
        expected.iter().map(String::as_str).collect(),
        "{text}"
    );

    // When the active team is not one of the leader's, the first of its teams stands for it.
    let mut state = read_state(&ws).unwrap();
    state["active_team_key"] = json!("solo");
    write_state(&ws, &state);
    let all = fx.json(&["leaders", "--all", "--json"]);
    assert_eq!(listed(&all, "LIVE"), live("alpha"), "{all:#}");
}

#[test]
#[serial(env)]
fn r_the_active_team_stands_for_its_leader_even_when_only_another_is_registered() {
    let fx = Fx::new("quiet");
    let ws = fx.env.workspace("quiet");
    let pane = fx.pane(&fx.server("quiet"));
    fx.state(&ws, "quiet", Fx::receiver(&pane), json!({}));
    fx.team(&ws, "heard", &pane);
    for args in [
        &["leaders", "--json"][..],
        &["leaders", "--all", "--json"],
        &["leaders", "--search", "heard", "--json"],
    ] {
        let v = fx.json(args);
        assert_eq!(
            listed(&v, "LIVE"),
            set([(&ws, "quiet", r#"["heard","quiet"]"#)]),
            "{args:?}: {v:#}"
        );
        assert_eq!(
            rows(&v)[0]["send_hint"],
            json!(format!(
                "team-agent send '{}::quiet/leader' 'message'",
                ws.display()
            )),
            "{v:#}"
        );
    }
}

// ---- 4. Search ------------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_search_finds_a_leader_by_any_of_its_teams_and_shows_it_whole() {
    let fx = Fx::new("search");
    let (ws, second, ..) = grouped(&fx);
    let crew = || set([(&ws, "crew", r#"["alpha","crew","zeta"]"#)]);
    let ws_name = ws.file_name().unwrap().to_str().unwrap();
    for (query, expected) in [
        ("ZETA", crew()),
        (
            "alpha",
            crew()
                .union(&set([(&second, "alpha", "-")]))
                .cloned()
                .collect(),
        ),
        (&format!("{ws_name}/ze"), crew()),
        ("solo", set([(&ws, "solo", "-")])),
        ("nothing-like-it", set([])),
    ] {
        for view in [&["leaders", "--json"][..], &["leaders", "--all", "--json"]] {
            let v = fx.json(&[view, &["--search", query]].concat());
            assert_eq!(
                listed(&v, "LIVE"),
                expected,
                "{view:?} --search {query}: {v:#}"
            );
        }
    }
    // The workspace path, and a query given without the flag.
    let v = fx.json(&["leaders", "--json", ws.to_str().unwrap()]);
    assert_eq!(
        listed(&v, "LIVE"),
        crew().union(&set([(&ws, "solo", "-")])).cloned().collect(),
        "{v:#}"
    );
}

#[test]
#[serial(env)]
fn r_search_matches_a_pane_provider_or_session_only_as_a_whole() {
    let fx = Fx::new("exact");
    let ws = fx.env.workspace("exact");
    let socket = fx.server("exact");
    // The panes are %1 to %11, so %1 is also the start of %10 and %11.
    let panes: Vec<_> = (1..=11).map(|_| fx.pane(&socket)).collect();
    assert_eq!(
        (panes[0].id.as_str(), panes[10].id.as_str()),
        ("%1", "%11"),
        "fixture"
    );
    for (n, pane) in panes.iter().enumerate() {
        fx.team(&ws, &format!("team-{n:02}"), pane);
    }
    let mut other = Fx::receiver(&panes[4]);
    other["provider"] = json!("grok");
    fx.state(&ws, "team-04", other, json!({}));
    let uuid = hex(&panes[2].session, 16);
    let mut wrong = Vec::new();
    for (query, expected) in [
        ("%1", vec![0]),
        ("%11", vec![10]),
        ("%", vec![]),
        ("Grok", vec![4]),
        ("gro", vec![]),
        (uuid.to_uppercase().as_str(), vec![2]),
        (&uuid[..12], vec![]),
    ] {
        let v = fx.json(&["leaders", "--search", query, "--json"]);
        let found: Vec<_> = rows(&v)
            .iter()
            .map(|row| row["team_key"].as_str().unwrap().to_string())
            .collect();
        if found
            != expected
                .iter()
                .map(|n: &usize| format!("team-{n:02}"))
                .collect::<Vec<_>>()
        {
            wrong.push(format!("--search {query}: {found:?}, not {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ---- 5. Prune reports -----------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_a_long_prune_preview_is_refused_and_a_long_prune_still_prunes() {
    let fx = Fx::new("prune");
    let ws = fx.env.workspace("prune");
    fx.team(&ws, "live", &fx.pane(&fx.server("prune")));
    let kept = fx.files();
    let candidates = |n: usize| {
        fx.deleted(n, 200);
        fx.files()
    };

    let before = candidates(40);
    let action = "Narrow with team-agent leaders --prune --dry-run --workspace PATH, or inspect entries with team-agent leaders --stale --search TEXT.";
    let v = fx.refused_json(&["leaders", "--prune", "--dry-run", "--json"]);
    assert_eq!(
        (
            &v["schema"],
            &v["match_count"],
            &v["counts"],
            &v["reasons"],
            &v["action"]
        ),
        (
            &json!("team-agent.leaders.v2"),
            &json!(41),
            &json!({"candidates": 40, "kept": 1}),
            &json!({"candidates": {"workspace_removed": 40}, "kept": {"LIVE": 1}}),
            &json!(action)
        ),
        "{v:#}"
    );
    let text = [
        too_large(41).as_str(),
        "candidates: 40 (workspace_removed: 40)",
        "kept: 1 (LIVE: 1)",
        action,
    ]
    .map(str::to_string);
    assert_eq!(fx.refused_text(&["leaders", "--prune", "--dry-run"]), text);
    assert_eq!(fx.files(), before, "a preview removes nothing");

    // The effect matters more than the report: the entries go, and counts replace the items.
    let v = fx.json(&["leaders", "--prune", "--json"]);
    assert_eq!(
        fx.files(),
        kept,
        "every deleted workspace is pruned and the live leader is kept"
    );
    let reasons = json!({"candidates": {"workspace_removed": 40}, "removed": {"workspace_removed": 40}, "kept": {"LIVE": 1}});
    assert_eq!(
        v["prune"],
        json!({
            "dry_run": false, "report_omitted": "output_too_large", "limit_bytes": LIMIT,
            "counts": {"candidates": 40, "removed": 40, "kept": 1}, "reasons": reasons
        }),
        "{v:#}"
    );
    assert_eq!(v["ok"], json!(true), "{v:#}");
    assert!(v.to_string().len() <= REFUSAL, "{v:#}");

    candidates(40);
    let text = fx.text(&["leaders", "--prune"]);
    assert_eq!(fx.files(), kept);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(
        (lines[0], *lines.last().unwrap()),
        (
            "dry_run: false",
            "Items omitted: the full report is over the 8192-byte limit."
        ),
        "{text}"
    );
    assert_eq!(
        lines[1..lines.len() - 1]
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "candidates: 40 (workspace_removed: 40)",
            "removed: 40 (workspace_removed: 40)",
            "kept: 1 (LIVE: 1)"
        ]),
        "{text}"
    );
}

#[test]
#[serial(env)]
fn g_a_short_prune_report_keeps_its_items() {
    let fx = Fx::new("short");
    let ws = fx.deleted(2, 0);
    let item =
        |team: &str| json!({"workspace": ws, "team_key": team, "reason": "workspace_removed"});
    let items = json!([item("left-000"), item("left-001")]);
    let preview = fx.json(&["leaders", "--prune", "--dry-run", "--json"]);
    assert_eq!(
        preview["prune"],
        json!({"dry_run": true, "candidates": items, "removed": [], "kept": [], "skipped": [], "errors": []}),
        "{preview:#}"
    );
    let done = fx.json(&["leaders", "--prune", "--json"]);
    assert_eq!(
        done["prune"],
        json!({"dry_run": false, "candidates": items, "removed": items, "kept": [], "skipped": [], "errors": []}),
        "{done:#}"
    );
    assert!(fx.files().is_empty());
}

// ---- 6. locate ------------------------------------------------------------------------------------

/// A member recorded with `status` (none if null) in `pane`.
fn seat(status: Value, pane: &Pane) -> Value {
    let mut row = json!({"provider": "fake", "pane_id": pane.id, "pane_pid": pane.pid, "tmux_socket": pane.socket, "tmux_endpoint": pane.socket});
    if !status.is_null() {
        row["status"] = status;
    }
    row
}

/// `main` and `also` have one live leader. `main` has a live member, three that can't be found and two that were
/// stopped. `old` and `still` have ended: their leader pane is gone, one member of `old` is recorded running
/// but gone, and the member of `still` still runs.
fn teams(fx: &Fx) -> (PathBuf, Pane) {
    let ws = fx.env.workspace("locate");
    let socket = fx.server("locate");
    let (leader, member, last) = (fx.pane(&socket), fx.pane(&socket), fx.pane(&socket));
    let gone = member.gone();
    let mut halted = seat(json!("running"), &gone);
    halted["explicit_stop"] = json!(true);
    fx.state(
        &ws,
        "main",
        Fx::receiver(&leader),
        json!({"agents": {
            "on": seat(json!("running"), &member), "lost": seat(json!("running"), &gone),
            "failed": seat(json!("failed"), &gone), "unknown": seat(Value::Null, &gone),
            "off": seat(json!("stopped"), &gone), "halted": halted
        }}),
    );
    fx.state(&ws, "also", Fx::receiver(&leader), json!({}));
    fx.state(&ws, "old", Fx::receiver(&gone), json!({"status": "shutdown", "agents": {
        "left": seat(json!("running"), &gone), "rest": seat(json!("stopped"), &gone), "idle": seat(json!("idle"), &gone)
    }}));
    fx.state(
        &ws,
        "still",
        Fx::receiver(&gone),
        json!({"status": "stopped", "agents": {"up": seat(json!("running"), &last)}}),
    );
    (ws, leader)
}

/// `team/agent` of every item of a list, sorted.
fn names(v: &Value, list: &str) -> Vec<String> {
    let items = v[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list}: {v:#}"));
    let mut names: Vec<_> = items
        .iter()
        .map(|item| {
            format!(
                "{}/{}",
                item["team"].as_str().unwrap(),
                item["agent"].as_str().unwrap()
            )
        })
        .collect();
    names.sort();
    names
}

const FAULTS: [&str; 4] = ["main/failed", "main/lost", "main/unknown", "old/left"];

#[test]
#[serial(env)]
fn r_locate_lists_what_is_live_or_missing_and_counts_what_was_stopped() {
    let fx = Fx::new("faults");
    let (ws, leader) = teams(&fx);
    let ws = ws.to_str().unwrap();
    let v = fx.json(&["locate", "--workspace", ws, "--json"]);
    assert_eq!(names(&v, "unavailable"), FAULTS, "{v:#}");
    assert_eq!(
        names(&v, "endpoints"),
        ["main/leader", "main/on", "still/up"],
        "one leader is one endpoint: {v:#}"
    );
    assert_eq!(
        v["hidden"],
        json!({"ended_team_seats": 4, "stopped_seats": 2}),
        "{v:#}"
    );
    for item in v["endpoints"].as_array().unwrap() {
        let both = (item["agent"] == "leader").then(|| json!(["also", "main"]));
        assert_eq!(item.get("team_keys"), both.as_ref(), "{item:#}");
        if both.is_some() {
            assert_eq!(
                (&item["pane_id"], &item["socket"]),
                (&json!(leader.id), &json!(leader.socket)),
                "{item:#}"
            );
        }
    }
    let text = fx.text(&["locate", "--workspace", ws]);
    let hidden = text
        .lines()
        .find_map(|line| line.strip_prefix("hidden: "))
        .unwrap_or_else(|| panic!("no hidden line: {text}"));
    assert_eq!(
        serde_json::from_str::<Value>(hidden).unwrap(),
        v["hidden"],
        "{text}"
    );

    let all = fx.json(&["locate", "--workspace", ws, "--all", "--json"]);
    assert_eq!(
        names(&all, "unavailable"),
        [
            "main/failed",
            "main/halted",
            "main/lost",
            "main/off",
            "main/unknown",
            "old/idle",
            "old/leader",
            "old/left",
            "old/rest",
            "still/leader",
        ],
        "{all:#}"
    );
    assert_eq!(names(&all, "endpoints"), names(&v, "endpoints"), "{all:#}");
    assert!(all.get("hidden").is_none(), "--all hides nothing: {all:#}");

    // One team by itself: nothing is joined, and only its own seats are counted.
    let one = fx.json(&["locate", "--workspace", ws, "--team", "main", "--json"]);
    assert_eq!(
        (names(&one, "unavailable"), names(&one, "endpoints")),
        (
            FAULTS[..3].iter().map(|s| s.to_string()).collect(),
            vec!["main/leader".into(), "main/on".into()]
        ),
        "{one:#}"
    );
    assert_eq!(
        one["hidden"],
        json!({"ended_team_seats": 0, "stopped_seats": 2}),
        "both keys are written: {one:#}"
    );
    assert!(
        one["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item.get("team_keys").is_none()),
        "{one:#}"
    );
    let quiet = fx.json(&["locate", "--workspace", ws, "--team", "also", "--json"]);
    assert_eq!(
        (names(&quiet, "endpoints"), quiet.get("hidden")),
        (vec!["also/leader".to_string()], None),
        "{quiet:#}"
    );
}

#[test]
#[serial(env)]
fn r_locate_search_narrows_the_lists_and_the_counts() {
    let fx = Fx::new("locate-search");
    let (ws, leader) = teams(&fx);
    let ws = ws.to_str().unwrap();
    for (query, endpoints, unavailable, hidden) in [
        ("ALSO", vec!["main/leader"], vec![], None),
        ("lost", vec![], vec!["main/lost"], None),
        (
            "OF",
            vec![],
            vec![],
            Some(json!({"ended_team_seats": 0, "stopped_seats": 1})),
        ),
        (
            "old",
            vec![],
            vec!["old/left"],
            Some(json!({"ended_team_seats": 3, "stopped_seats": 0})),
        ),
        (leader.id.as_str(), vec!["main/leader"], vec![], None),
        ("%", vec![], vec![], None),
        ("Codex", vec!["main/leader"], vec![], None),
        ("code", vec![], vec![], None),
        ("nothing-like-it", vec![], vec![], None),
    ] {
        let v = fx.json(&["locate", "--workspace", ws, "--search", query, "--json"]);
        assert_eq!(
            (names(&v, "endpoints"), names(&v, "unavailable")),
            (
                endpoints.iter().map(|s| s.to_string()).collect(),
                unavailable
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
            ),
            "--search {query}: {v:#}"
        );
        assert_eq!(v.get("hidden"), hidden.as_ref(), "--search {query}: {v:#}");
    }
    let all = fx.json(&[
        "locate",
        "--workspace",
        ws,
        "--all",
        "--search",
        "old",
        "--json",
    ]);
    assert_eq!(
        names(&all, "unavailable"),
        ["old/idle", "old/leader", "old/left", "old/rest"],
        "{all:#}"
    );
    let blank = fx.cli(&["locate", "--workspace", ws, "--search", " "]);
    assert_eq!(blank.status.code(), Some(2), "{blank:?}");
    let said = [blank.stdout, blank.stderr].concat();
    assert!(
        String::from_utf8_lossy(&said).contains("locate --search cannot be blank"),
        "{}",
        String::from_utf8_lossy(&said)
    );
}

#[test]
#[serial(env)]
fn r_locate_is_printed_up_to_8192_bytes_and_refused_above() {
    let fx = Fx::new("locate-limit");
    let ws = fx.env.workspace("limit");
    let gone = fx.pane(&fx.server("limit")).gone();
    let args = ["locate", "--workspace", ws.to_str().unwrap()];
    // One seat that could not be started, in a team whose name is the padding.
    let pad = |team: &str| {
        let record = json!({"team_key": team, "status": "alive", "agents": {"a": seat(json!("failed"), &gone)}});
        write_state(
            &ws,
            &json!({"active_team_key": team, "teams": {team: record}}),
        );
    };
    fx.limit(&args, &pad);
    fx.limit(&[&args[..], &["--json"]].concat(), &pad);
}

#[test]
#[serial(env)]
fn r_a_long_locate_is_refused_with_at_most_sixteen_reasons() {
    let fx = Fx::new("locate-refusal");
    let ws = fx.env.workspace("refusal");
    let socket = fx.server("refusal");
    let (leader, member) = (fx.pane(&socket), fx.pane(&socket));
    // A member with no pane is reported as "<name> has no tmux pane", so its name sets the reason up to a colon.
    let mut agents = serde_json::Map::new();
    let mut add =
        |name: String| agents.insert(name, json!({"provider": "fake", "status": "running"}));
    for kind in 0..20 {
        // fault_00 is the most frequent and fault_19 the rarest.
        for n in 0..=(20 - kind) {
            add(format!("fault_{kind:02}:{n}"));
        }
    }
    // Not keys, however frequent: other characters, and 65 of the right ones.
    for n in 0..30 {
        add(format!("Not a key:{n}"));
        add(format!("{}:{n}", "long_".repeat(13)));
    }
    let count = agents.len();
    agents.insert("on".into(), seat(json!("running"), &member));
    agents.insert("off".into(), seat(json!("stopped"), &member.gone()));
    fx.state(
        &ws,
        "main",
        Fx::receiver(&leader),
        json!({"agents": agents}),
    );
    fx.state(
        &ws,
        "old",
        Fx::receiver(&leader.gone()),
        json!({"status": "shutdown"}),
    );

    let mut reasons: Vec<(String, usize)> = (0..16)
        .map(|kind| (format!("fault_{kind:02}"), 21 - kind))
        .collect();
    let other = (16..20).map(|kind| 21 - kind).sum::<usize>() + 60;
    reasons.push(("other".into(), other));
    let as_json: serde_json::Map<_, _> = reasons
        .iter()
        .map(|(key, n)| (key.clone(), json!(n)))
        .collect();
    reasons.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let as_text = reasons
        .iter()
        .map(|(key, n)| format!("{key}: {n}"))
        .collect::<Vec<_>>()
        .join(", ");

    let args = ["locate", "--workspace", ws.to_str().unwrap()];
    for (flag, listed, hidden, narrow) in [
        (
            None,
            count,
            Some(json!({"ended_team_seats": 1, "stopped_seats": 1})),
            "--search TEXT",
        ),
        (Some("--all"), count + 2, None, "--all --search TEXT"),
    ] {
        let args: Vec<_> = args.into_iter().chain(flag).collect();
        let action = format!("Narrow with team-agent locate {narrow}, or add --team NAME.");
        let v = fx.refused_json(&[&args[..], &["--json"]].concat());
        assert_eq!(
            (&v["match_count"], &v["counts"]),
            (
                &json!(listed + 2),
                &json!({"endpoints": 2, "unavailable": listed})
            ),
            "{v:#}"
        );
        assert_eq!(
            (v.get("hidden"), &v["action"]),
            (hidden.as_ref(), &json!(action)),
            "{v:#}"
        );
        let text = fx.refused_text(&args);
        assert_eq!(
            (text[0].as_str(), text[1].as_str(), text.last().unwrap()),
            (too_large(listed + 2).as_str(), "endpoints: 2", &action),
            "{text:#?}"
        );
        if hidden.is_some() {
            assert_eq!(
                v["reasons"],
                json!({"unavailable": as_json}),
                "the sixteen most frequent, and the rest as other: {v:#}"
            );
            assert_eq!(
                text[2..4],
                [
                    format!("unavailable: {count} ({as_text})"),
                    "hidden: ended_team_seats 1, stopped_seats 1".into()
                ],
                "{text:#?}"
            );
            assert_eq!(text.len(), 5, "{text:#?}");
        } else {
            let kinds = v["reasons"]["unavailable"].as_object().unwrap();
            let total: u64 = kinds.values().map(|n| n.as_u64().unwrap()).sum();
            assert_eq!((kinds.len(), total as usize), (17, listed), "{v:#}");
            assert_eq!(text.len(), 4, "{text:#?}");
        }
    }
    // One team alone can be too long as well, and a search always narrows it.
    fx.refused_json(&[&args[..], &["--team", "main", "--json"]].concat());
    let found = fx.json(
        &[
            &args[..],
            &["--team", "main", "--search", "fault_19", "--json"],
        ]
        .concat(),
    );
    assert_eq!(
        names(&found, "unavailable"),
        ["main/fault_19:0", "main/fault_19:1"],
        "{found:#}"
    );
}

#[test]
#[serial(env)]
fn r_locate_help_matches_the_catalog() {
    let fx = Fx::new("help");
    let catalog: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/wp_t7/catalog.json")).unwrap();
    let golden = catalog
        .iter()
        .find(|row| row["argv"] == json!(["locate", "--help"]))
        .unwrap();
    let out = fx.cli(&["locate", "--help"]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        golden["stdout"].as_str().unwrap()
    );
}
