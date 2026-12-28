//! RED suite: `team-agent leaders` signal-to-noise (incident card `leaders-snr`).
//!
//! Live incident (2026-11-29): `team-agent leaders --json` printed 1589 lines,
//! all 63 rows LIVE. 32 rows were leaked unit-test fixtures. The other noise
//! sources were a fail-open liveness probe, pane-id reuse on a shared tmux
//! socket, the `shutdown` team status not counting as terminal, a prune that
//! could not retire anything (0 of 1137 entries), and verbose rows that printed
//! the socket twice.
//!
//! Every test drives the real CLI inside a hermetic HOME and fixture-owned tmux
//! sockets. Each test asserts only what a user sees on stdout and the files in
//! the hermetic registry. Each liveness test also carries a positive control:
//! a genuine live leader must stay LIVE.
//!
//! Run (one command, so the lib unit-test binary used by R8 is fresh):
//!   cargo test -p team-agent --locked --lib --test leaders_snr_red -- leaders_snr --test-threads=1
//!
//! ---
//! purpose: leaders SNR red contract (R1-R9)
//! contract:
//!   provides:
//!     - liveness, prune, compact human/JSON faces, probe cost, test isolation, --workspace filter
//!   depends:
//!     - tests/support/hermetic.rs
//!   boundary:
//!     - hermetic HOME and fixture-owned tmux sockets only; never touches the real registry
//! maturity: red
//! ---

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};

use hermetic_guard::{fixture_tmux_binary, short_tmux_socket, HermeticTestEnv};

static N: AtomicU64 = AtomicU64::new(0);

fn next() -> u64 {
    N.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Leader {
    ws: PathBuf,
    team: String,
    socket: PathBuf,
    pane: String,
    uuid: String,
    registry: PathBuf,
}

impl Leader {
    fn address(&self) -> String {
        format!("{}::{}/leader", self.ws.display(), self.team)
    }
    fn ws_str(&self) -> String {
        self.ws.display().to_string()
    }
    fn socket_str(&self) -> String {
        self.socket.display().to_string()
    }
}

struct Fx {
    env: HermeticTestEnv,
    tmux: PathBuf,
    stub: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::enter(&format!("snr-{tag}"));
        let tmux = fixture_tmux_binary();
        let bin = env.root().join("bin");
        std::fs::create_dir_all(&bin).expect("create stub bin");
        // The leader pane runs a provider-named process (`codex` -> /bin/cat),
        // the same stub the E7 registry contracts use.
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

    /// A fixture-owned tmux server kept alive by a `keep` session.
    fn server(&self, tag: &str) -> PathBuf {
        let socket = short_tmux_socket(&format!("snr-{tag}"));
        let keep = format!("keep-{}", next());
        let out = self.tmux(&socket, &["new-session", "-d", "-s", &keep, "exec sleep 900"]);
        assert!(out.status.success(), "fixture: start tmux server: {out:?}");
        self.env.register_owned_tmux_socket(&socket);
        socket
    }

    /// A new session on `socket` whose single pane runs the provider stub.
    fn pane(&self, socket: &Path, session: &str) -> (String, u32) {
        let root = self.env.root().display().to_string();
        let stub = self.stub.display().to_string();
        let out = self.tmux(
            socket,
            &["new-session", "-d", "-s", session, "-c", &root, "-P", "-F", "#{pane_id} #{pane_pid}", &stub],
        );
        assert!(out.status.success(), "fixture: new pane: {out:?}");
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (pane, pid) = text.split_once(' ').expect("pane id and pid");
        let pid: u32 = pid.parse().expect("pane pid");
        self.env.register_owned_pid(pid);
        (pane.to_string(), pid)
    }

    fn workspace(&self, tag: &str) -> PathBuf {
        self.env.workspace(tag)
    }

    /// Canonical state for one team. Several teams may share a workspace.
    fn seed(&self, ws: &Path, team: &str, receiver: Option<Value>, status: &str) {
        let ws_s = ws.display().to_string();
        let mut state = team_agent::state::persist::load_runtime_state(ws)
            .ok()
            .filter(|state| state.get("teams").and_then(Value::as_object).is_some_and(|t| !t.is_empty()))
            .unwrap_or_else(|| {
                json!({
                    "active_team_key": team,
                    "team_key": team,
                    "status": status,
                    "workspace": ws_s,
                    "team_dir": ws_s,
                    "transport": {"kind": "tmux"},
                    "agents": {},
                    "teams": {}
                })
            });
        let mut entry = json!({
            "team_key": team,
            "status": status,
            "workspace": ws_s,
            "team_dir": ws_s,
            "agents": {}
        });
        if let Some(receiver) = receiver {
            entry["owner_epoch"] = receiver["owner_epoch"].clone();
            entry["leader_receiver"] = receiver;
        }
        state["teams"][team] = entry;
        team_agent::state::persist::save_runtime_state(ws, &state).expect("save runtime state");
    }

    /// A schema-v1 discovery entry, written the way binding hooks write it:
    /// `channel` is a copy of the receiver.
    fn register(&self, ws: &Path, team: &str, channel: Value) -> PathBuf {
        let dir = self.env.home().join(".team-agent/leaders");
        std::fs::create_dir_all(&dir).expect("registry dir");
        let ws_s = ws.display().to_string();
        let hash = hash12(&ws_s);
        let short = ws.file_name().and_then(|n| n.to_str()).unwrap_or("workspace").to_string();
        let entry = json!({
            "schema_version": 1,
            "delivery_name": team,
            "qualified_name": format!("{short}/{team}"),
            "stable_qualified_name": format!("{hash}/{team}"),
            "aliases": [],
            "workspace": ws_s,
            "workspace_hash": hash,
            "workspace_short": short,
            "team_key": team,
            "transport_kind": "direct_tmux",
            "channel": channel,
            "owner_epoch": 1,
            "attached_at": "2026-11-29T00:00:00Z",
            "updated_at": "2026-11-29T00:00:00Z",
            "source": "claim-leader",
            "status": "attached"
        });
        let path = dir.join(format!("{hash}__{team}.json"));
        std::fs::write(&path, serde_json::to_string_pretty(&entry).unwrap()).expect("write registry entry");
        path
    }

    /// An identity-complete receiver, shaped like production `leader_receiver`.
    fn receiver(socket: Option<&Path>, pane: &str, session: Option<&str>, pid: Option<u32>, uuid: &str) -> Value {
        let mut r = json!({
            "mode": "direct_tmux",
            "status": "attached",
            "provider": "codex",
            "pane_id": pane,
            "session_name": session,
            "leader_session_uuid": uuid,
            "owner_epoch": 1,
            "attached_at": "2026-11-29T00:00:00Z",
            "discovery": "claim_leader"
        });
        if let Some(socket) = socket {
            r["tmux_socket"] = json!(socket.display().to_string());
        }
        if let Some(pid) = pid {
            r["pane_pid"] = json!(pid);
        }
        r
    }

    /// A genuine live leader: a live provider pane whose session and pid match
    /// the recorded receiver, plus its registry entry.
    fn live_leader_in(&self, ws: &Path, team: &str, socket: &Path) -> Leader {
        let n = next();
        let session = format!("team-agent-leader-codex-{team}-{n}");
        let (pane, pid) = self.pane(socket, &session);
        let uuid = uuid_for(&session);
        let receiver = Self::receiver(Some(socket), &pane, Some(&session), Some(pid), &uuid);
        self.seed(ws, team, Some(receiver.clone()), "alive");
        let registry = self.register(ws, team, receiver);
        Leader { ws: ws.to_path_buf(), team: team.to_string(), socket: socket.to_path_buf(), pane, uuid, registry }
    }

    /// HF-1 (#571): a genuine live leader whose receiver record also carries
    /// `extra` fields (copied into its registry channel, as binding hooks do).
    fn live_leader_with(&self, tag: &str, team: &str, extra: Value) -> Leader {
        let ws = self.workspace(tag);
        let socket = self.server(tag);
        let session = format!("team-agent-leader-codex-{team}-{}", next());
        let (pane, pid) = self.pane(&socket, &session);
        let uuid = uuid_for(&session);
        let mut receiver = Self::receiver(Some(&socket), &pane, Some(&session), Some(pid), &uuid);
        for (key, value) in extra.as_object().expect("extra receiver fields") {
            receiver[key] = value.clone();
        }
        self.seed(&ws, team, Some(receiver.clone()), "alive");
        let registry = self.register(&ws, team, receiver);
        Leader { ws, team: team.to_string(), socket, pane, uuid, registry }
    }

    fn live_leader(&self, tag: &str, team: &str) -> Leader {
        let ws = self.workspace(tag);
        let socket = self.server(tag);
        self.live_leader_in(&ws, team, &socket)
    }

    /// A registry entry whose workspace directory was deleted; its parent exists.
    fn gone_workspace_entry(&self, tag: &str) -> (PathBuf, PathBuf) {
        let parent = self.env.root().join(format!("gone-parent-{tag}-{}", next()));
        let ws = parent.join("ws");
        std::fs::create_dir_all(&ws).expect("create soon-gone workspace");
        let ws = std::fs::canonicalize(ws).unwrap();
        let path = self.register(&ws, "current", json!({"pane_id": "%1"}));
        std::fs::remove_dir_all(&ws).expect("delete workspace");
        assert!(parent.is_dir());
        (ws, path)
    }

    fn cli(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cli_env(cwd, args, &[])
    }

    /// Fixture workspaces live under the system temp dir, which the default `leaders`
    /// view hides; list from a private TMPDIR so they count as ordinary workspaces.
    /// `extra` may still override TMPDIR.
    fn cli_env(&self, cwd: &Path, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let listing = self.env.root().join("listing-tmp");
        std::fs::create_dir_all(&listing).expect("listing TMPDIR");
        let listing = listing.display().to_string();
        let mut env = vec![("TMPDIR", listing.as_str())];
        env.extend_from_slice(extra);
        self.env.run_cli_env(cwd, args, &env)
    }

    fn json(&self, cwd: &Path, args: &[&str]) -> Value {
        let out = self.cli(cwd, args);
        parse_json(&out, &args.join(" "))
    }

    fn registry_files(&self) -> BTreeSet<PathBuf> {
        self.env.registry_entries().into_iter().map(|(p, _)| p).collect()
    }
}

#[test]
#[serial(env)]
fn default_discovery_discloses_the_stale_match_that_blocks_a_short_name() {
    let fx = Fx::new("stale-match");
    let a = fx.live_leader("left", "alpha");
    let b = fx.live_leader("right", "alpha");
    assert!(fx.tmux(&b.socket, &["kill-pane", "-t", &b.pane]).status.success());
    let all = fx.json(&a.ws, &["leaders", "--all", "--json"]);
    assert_eq!(status_of(&all, &a.ws, "alpha").as_deref(), Some("LIVE"));
    assert_eq!(status_of(&all, &b.ws, "alpha").as_deref(), Some("STALE"));
    let send = fx.cli(&a.ws, &["send", "--to-leader", "alpha", "scope control", "--mailbox", "--json"]);
    assert!(!send.status.success() && text(&send).contains("ambiguous"));
    let visible = fx.json(&a.ws, &["leaders", "--json"]);
    assert_eq!(rows(&visible).len(), 1);
    assert!(visible["ambiguous_names"].as_array().unwrap().iter()
        .any(|v| v.as_str().or_else(|| v["name"].as_str()) == Some("alpha")),
        "default discovery hid the reason short-name send is refused: {visible}");
}

fn hash12(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

fn uuid_for(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn text(out: &Output) -> String {
    format!(
        "exit={:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn parse_json(out: &Output, label: &str) -> Value {
    assert!(out.status.success(), "`leaders {label}` must exit 0:\n{}", text(out));
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("`leaders {label}` stdout must be JSON ({e}):\n{}", text(out)))
}

fn rows(v: &Value) -> Vec<Value> {
    v["leaders"].as_array().cloned().unwrap_or_default()
}

fn row_for<'a>(rows: &'a [Value], ws: &Path, team: &str) -> Option<&'a Value> {
    let ws = ws.display().to_string();
    rows.iter().find(|r| r["workspace"].as_str() == Some(ws.as_str()) && r["team_key"].as_str() == Some(team))
}

fn status_of(v: &Value, ws: &Path, team: &str) -> Option<String> {
    row_for(&rows(v), ws, team).and_then(|r| r["status"].as_str()).map(str::to_string)
}

fn assert_live(fx: &Fx, l: &Leader, label: &str) {
    let v = fx.json(&l.ws, &["leaders", "--json"]);
    assert_eq!(
        status_of(&v, &l.ws, &l.team).as_deref(),
        Some("LIVE"),
        "{label} POSITIVE CONTROL: a genuine live leader (pane alive, recorded session and pid match) must be LIVE in the default view: {v:#}"
    );
}

/// The default view must not list the row; `--all` must list it as STALE.
fn assert_not_live(fx: &Fx, cwd: &Path, ws: &Path, team: &str, label: &str) {
    let v = fx.json(cwd, &["leaders", "--json"]);
    assert!(
        row_for(&rows(&v), ws, team).is_none(),
        "{label}: the default view lists only live leaders; {}::{team} must not be listed: {v:#}",
        ws.display()
    );
    let all = fx.json(cwd, &["leaders", "--all", "--json"]);
    assert_eq!(
        status_of(&all, ws, team).as_deref(),
        Some("STALE"),
        "{label}: `--all` must still show {}::{team}, as STALE: {all:#}",
        ws.display()
    );
    let human = fx.cli(cwd, &["leaders"]);
    let human_text = String::from_utf8_lossy(&human.stdout).to_string();
    let ws_line = ws.display().to_string();
    assert!(
        !human_text.contains(&format!("{ws_line}::{team}/leader"))
            && !human_text.lines().any(|l| l.contains(&format!("--workspace '{ws_line}' --team '{team}'")))
            && (ws == cwd || !human_text.lines().any(|l| l == ws_line)),
        "{label}: the human default view must not show a non-live leader:\n{}",
        text(&human)
    );
}

fn prune_set(v: &Value, key: &str) -> BTreeSet<(String, String)> {
    v["prune"][key]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|i| {
            (
                i["workspace"].as_str().unwrap_or_default().to_string(),
                i["team_key"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn key(ws: &Path, team: &str) -> (String, String) {
    (ws.display().to_string(), team.to_string())
}

// ---------------------------------------------------------------------------
// R1: no probeable locator -> never LIVE
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r1_receiver_without_recorded_endpoint_is_never_live() {
    let fx = Fx::new("r1");
    let control = fx.live_leader("r1-control", "r1-control");

    // The leader pane is alive and its session and pid match, but neither the
    // canonical receiver nor the registry channel records a tmux endpoint.
    // Nothing tells the listing which server to probe, so the row cannot be
    // proven live. (Live incident: 22 leaked rows had no tmux_socket and were
    // reported LIVE without any probe.)
    let ws = fx.workspace("r1-nosock");
    let socket = fx.server("r1-nosock");
    let session = format!("team-agent-leader-codex-r1-{}", next());
    let (pane, pid) = fx.pane(&socket, &session);
    let receiver = Fx::receiver(None, &pane, Some(&session), Some(pid), &uuid_for(&session));
    fx.seed(&ws, "r1-nosock", Some(receiver.clone()), "alive");
    fx.register(&ws, "r1-nosock", receiver);

    assert_live(&fx, &control, "R1");
    assert_not_live(&fx, &control.ws, &ws, "r1-nosock", "R1 receiver without a recorded tmux endpoint");
}

// ---------------------------------------------------------------------------
// R2: pane id reused by an unrelated session -> not LIVE
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r2_pane_id_reused_by_unrelated_session_is_not_live() {
    let fx = Fx::new("r2");
    let socket = fx.server("r2-shared");
    // Positive control on the same server.
    let control_ws = fx.workspace("r2-control");
    let control = fx.live_leader_in(&control_ws, "r2-control", &socket);

    // The recorded pane id exists on the recorded socket, but an unrelated
    // session owns it now. Its process even has the provider name. The receiver
    // recorded a different session_name and no pane_pid. (Live incident: real
    // rows whose recorded session differs from the session that owns the pane
    // id now.)
    let (foreign_pane, _) = fx.pane(&socket, &format!("unrelated-{}", next()));
    let ws = fx.workspace("r2-reused");
    let recorded_session = format!("team-agent-leader-codex-ghost-{}", next());
    let receiver = Fx::receiver(Some(&socket), &foreign_pane, Some(&recorded_session), None, &uuid_for(&recorded_session));
    fx.seed(&ws, "r2-reused", Some(receiver.clone()), "alive");
    fx.register(&ws, "r2-reused", receiver);

    // Same pane, recorded pid mismatch (session not recorded).
    let ws_pid = fx.workspace("r2-pid");
    let receiver = Fx::receiver(Some(&socket), &foreign_pane, None, Some(999_999), "r2pidmismatchuuid0000000000000000");
    fx.seed(&ws_pid, "r2-pid", Some(receiver.clone()), "alive");
    fx.register(&ws_pid, "r2-pid", receiver);

    assert_live(&fx, &control, "R2");
    assert_not_live(&fx, &control.ws, &ws, "r2-reused", "R2 recorded session_name differs from the session that owns the pane");
    assert_not_live(&fx, &control.ws, &ws_pid, "r2-pid", "R2 recorded pane_pid differs from the pane's pid");
}

#[test]
#[serial(env)]
fn leaders_snr_r2b_receiver_without_any_identity_evidence_is_not_live() {
    let fx = Fx::new("r2b");
    let socket = fx.server("r2b-shared");
    let control_ws = fx.workspace("r2b-control");
    let control = fx.live_leader_in(&control_ws, "r2b-control", &socket);

    // pane_id and socket are recorded, but neither session_name nor pane_pid
    // is. An unrelated provider-named process occupies that pane id. (Live
    // incident: 10 leaked rows pointed at the user's default socket, pane %5,
    // owned by an unrelated `node` process.)
    let (foreign_pane, _) = fx.pane(&socket, &format!("unrelated-{}", next()));
    let ws = fx.workspace("r2b-anon");
    let receiver = Fx::receiver(Some(&socket), &foreign_pane, None, None, "r2banonymousuuid0000000000000000");
    fx.seed(&ws, "r2b-anon", Some(receiver.clone()), "alive");
    fx.register(&ws, "r2b-anon", receiver);

    assert_live(&fx, &control, "R2b");
    assert_not_live(&fx, &control.ws, &ws, "r2b-anon", "R2b receiver records no session_name and no pane_pid");
}

// ---------------------------------------------------------------------------
// R3: team status "shutdown" (what `team-agent stop` writes) is terminal
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r3_shutdown_team_is_not_live_even_while_leader_pane_survives() {
    let fx = Fx::new("r3");
    let socket = fx.server("r3");
    let ws = fx.workspace("r3");
    let control = fx.live_leader_in(&ws, "r3-control", &socket);
    // A second team led by a genuine live pane, after a clean `stop`:
    // `team-agent stop` writes team status "shutdown" and the leader pane
    // stays open.
    let stopped = fx.live_leader_in(&ws, "r3-stopped", &socket);
    let state = team_agent::state::persist::load_runtime_state(&ws).unwrap();
    let receiver = state["teams"]["r3-stopped"]["leader_receiver"].clone();
    fx.seed(&ws, "r3-stopped", Some(receiver), "shutdown");

    assert_live(&fx, &control, "R3");
    assert_not_live(&fx, &ws, &ws, &stopped.team, "R3 team status \"shutdown\"");

    let dry = fx.json(&ws, &["leaders", "--prune", "--dry-run", "--json"]);
    let candidates = prune_set(&dry, "candidates");
    assert!(
        candidates.contains(&key(&ws, "r3-stopped")),
        "R3: a shutdown team is retired, so `--prune --dry-run` must list it as a candidate: {dry:#}"
    );
    assert!(
        !candidates.contains(&key(&ws, "r3-control")),
        "R3: the live control must never be a prune candidate: {dry:#}"
    );
}

// ---------------------------------------------------------------------------
// R4: explicit prune retires dead panes and deleted workspaces (D1, D2)
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r4_prune_retires_dead_panes_and_deleted_workspaces_but_keeps_unmounted_roots() {
    let fx = Fx::new("r4");
    let socket = fx.server("r4");
    let live = fx.live_leader("r4-live", "r4-live");

    // D1a: leader pane killed; its tmux server is still running.
    let dead_ws = fx.workspace("r4-dead");
    let dead = fx.live_leader_in(&dead_ws, "r4-dead", &socket);
    let out = fx.tmux(&socket, &["kill-pane", "-t", &dead.pane]);
    assert!(out.status.success(), "fixture: kill leader pane: {out:?}");

    // D1b: the whole tmux server of the leader is gone.
    let gone_srv = fx.live_leader("r4-srvgone", "r4-srvgone");
    let _ = fx.tmux(&gone_srv.socket, &["kill-server"]);
    let _ = std::fs::remove_file(&gone_srv.socket);

    // D2: workspace directory deleted, parent directory still present.
    let (gone_ws, gone_path) = fx.gone_workspace_entry("r4");

    // D2 guard: unmounted volume root. The workspace's parent chain is absent,
    // like /Volumes/nvme/... while the disk is unmounted.
    // It is outside every system temp root, where an absent parent proves nothing (M75).
    let unmounted = PathBuf::from(format!("/Volumes/unmounted-vol-{}-{}", std::process::id(), next())).join("Projects").join("ws");
    assert!(!unmounted.parent().unwrap().exists(), "fixture: the volume is absent");
    let unmounted_path = fx.register(&unmounted, "current", json!({"pane_id": "%1"}));

    let before = fx.registry_files();
    let dry = fx.json(&live.ws, &["leaders", "--prune", "--dry-run", "--json"]);
    let expected: BTreeSet<_> = [
        key(&dead_ws, "r4-dead"),
        key(&gone_srv.ws, "r4-srvgone"),
        key(&gone_ws, "current"),
    ]
    .into_iter()
    .collect();
    let candidates = prune_set(&dry, "candidates");
    assert_eq!(
        candidates, expected,
        "R4 dry-run: candidates must be exactly the confirmed-dead leader panes (pane gone, or its server gone) and the deleted workspace whose parent exists: {dry:#}"
    );
    assert_eq!(fx.registry_files(), before, "R4: --dry-run must not delete anything");

    let pruned = fx.json(&live.ws, &["leaders", "--prune", "--json"]);
    assert_eq!(pruned["ok"], json!(true), "R4: prune must succeed: {pruned:#}");
    assert_eq!(prune_set(&pruned, "removed"), expected, "R4: removed must equal the dry-run candidates: {pruned:#}");
    assert!(!dead.registry.exists() && !gone_srv.registry.exists() && !gone_path.exists(), "R4: retired entries must be deleted");
    assert!(live.registry.exists(), "R4: the live leader entry must be kept");
    assert!(unmounted_path.exists(), "R4: an entry under an absent (unmounted) root must be kept: {pruned:#}");
    assert_live(&fx, &live, "R4 after prune");
}

// ---------------------------------------------------------------------------
// R5: compact human face (D4 + operator dedupe directive)
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r5_human_default_is_one_compact_row_per_live_leader_with_hidden_footer() {
    let fx = Fx::new("r5");
    let a = fx.live_leader("r5-a", "alpha-docs");
    let b = fx.live_leader("r5-b", "beta-ops");
    for i in 0..30 {
        fx.gone_workspace_entry(&format!("r5-{i}"));
    }
    let socket = fx.server("r5-dead");
    for i in 0..2 {
        let ws = fx.workspace(&format!("r5-dead-{i}"));
        let dead = fx.live_leader_in(&ws, &format!("dead-{i}"), &socket);
        let _ = fx.tmux(&socket, &["kill-pane", "-t", &dead.pane]);
    }
    let hidden = 32;

    let out = fx.cli(&a.ws, &["leaders"]);
    let report = text(&out);
    assert!(out.status.success(), "R5: `leaders` must exit 0:\n{report}");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut bad: Vec<String> = Vec::new();

    if lines.len() > 4 {
        bad.push(format!("R5.lines: 2 live leaders + {hidden} hidden stale entries render at most 4 non-empty lines (optional header, 2 rows, 1 footer); got {}", lines.len()));
    }
    // Each workspace has one live leader, so its row is exactly the workspace directory (M66).
    for l in [&a, &b] {
        let hits: Vec<&&str> = lines.iter().filter(|line| line.contains(&l.ws_str())).collect();
        if hits != [&l.ws_str().as_str()] {
            bad.push(format!("R5.directory: exactly one row, holding only the directory `{}`; got {hits:?}", l.ws_str()));
        }
    }
    if lines.iter().any(|line| line.split(|c: char| c.is_whitespace()).find(|s| !s.is_empty()) == Some("leader")) {
        bad.push("R5.constant-column: no constant `leader` column".to_string());
    }
    for noise in ["team-agent send", "Complete the task and reply to the leader."] {
        if stdout.contains(noise) {
            bad.push(format!("R5.boilerplate: no per-row send boilerplate ({noise:?})"));
        }
    }
    for l in [&a, &b] {
        if stdout.contains(&l.socket_str()) {
            bad.push(format!("R5.socket: the human view prints no tmux socket paths ({})", l.socket_str()));
        }
    }
    match lines.iter().find(|line| line.contains("--stale") && line.contains("--prune")) {
        None => bad.push("R5.footer: a footer names --stale and --prune when stale entries are hidden".to_string()),
        Some(footer) if !footer.split(|c: char| !c.is_ascii_digit()).any(|n| n == hidden.to_string()) => {
            bad.push(format!("R5.footer-count: the footer states the hidden stale count ({hidden}): {footer}"))
        }
        Some(_) => {}
    }
    assert!(bad.is_empty(), "R5 violations:\n  - {}\n{report}", bad.join("\n  - "));
}

// ---------------------------------------------------------------------------
// R6: compact, non-duplicative JSON (D3 + operator dedupe directive; r02 fields kept)
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r6_json_default_is_compact_non_duplicative_and_keeps_locator_fields() {
    let fx = Fx::new("r6");
    let a = fx.live_leader("r6-a", "alpha");
    let b = fx.live_leader("r6-b", "alpha");
    let c = fx.live_leader("r6-c", "gamma-ci");
    let mut stale = Vec::new();
    for i in 0..40 {
        stale.push(fx.gone_workspace_entry(&format!("r6-{i}")).1);
    }

    let out = fx.cli(&a.ws, &["leaders", "--json"]);
    let v = parse_json(&out, "--json");
    let all_rows = rows(&v);
    let mut bad: Vec<String> = Vec::new();
    if v.get("status_wire_values").is_some() {
        bad.push("R6.constant: no constant `status_wire_values` descriptor on every call".to_string());
    }

    for l in [&a, &b, &c] {
        let Some(row) = row_for(&all_rows, &l.ws, &l.team) else {
            bad.push(format!("R6.listed: live leader {} must be listed (rows keyed by `workspace` + `team_key`)", l.address()));
            continue;
        };
        let id = l.address();
        let obj = row.as_object().unwrap();
        // r02 locator fields (multi_leader_isolation_red) stay.
        if row["status"] != json!("LIVE") {
            bad.push(format!("R6.r02 {id}: status LIVE"));
        }
        if row["pane_id"].as_str() != Some(l.pane.as_str()) {
            bad.push(format!("R6.r02 {id}: pane_id = {}", l.pane));
        }
        if row["provider"].as_str() != Some("codex") {
            bad.push(format!("R6.r02 {id}: provider = codex"));
        }
        if row["leader_session_uuid"].as_str() != Some(l.uuid.as_str()) {
            bad.push(format!("R6.r02 {id}: leader_session_uuid = {}", l.uuid));
        }
        match row["tmux_endpoint"].as_str() {
            Some(endpoint) if std::fs::canonicalize(endpoint).ok() == std::fs::canonicalize(&l.socket).ok() => {
                let serialized = serde_json::to_string(row).unwrap();
                if serialized.matches(endpoint).count() != 1 {
                    bad.push(format!("R6.socket-once {id}: the socket path appears exactly once per row; got {}", serialized.matches(endpoint).count()));
                }
            }
            _ => bad.push(format!("R6.r02 {id}: tmux_endpoint = {}", l.socket_str())),
        }
        if !row["send_hint"].as_str().is_some_and(|h| h.contains(&id)) {
            bad.push(format!("R6.r02 {id}: send_hint carries `{id}`"));
        }
        if obj.contains_key("tmux_socket") {
            bad.push(format!("R6.socket-key {id}: one socket key only (tmux_endpoint); drop tmux_socket"));
        }
        let strings: Vec<(&String, &str)> = obj
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k, s)))
            .filter(|(_, s)| s.chars().count() >= 4)
            .collect();
        for (i, (k1, s1)) in strings.iter().enumerate() {
            for (k2, s2) in &strings[i + 1..] {
                if s1 == s2 {
                    bad.push(format!("R6.duplicate {id}: keys `{k1}` and `{k2}` carry the same value {s1:?}"));
                }
            }
        }
        if obj.len() > 10 {
            bad.push(format!("R6.keys {id}: at most 10 keys per row; got {}: {:?}", obj.len(), obj.keys().collect::<Vec<_>>()));
        }
    }

    // D3: ambiguity is reported among visible rows, by name only. The rows
    // already carry every address, so no workspace paths are re-listed.
    let ambiguous = v["ambiguous_names"].as_array().cloned().unwrap_or_default();
    let names: BTreeSet<String> = ambiguous
        .iter()
        .filter_map(|i| i.as_str().or_else(|| i["name"].as_str()).map(str::to_string))
        .collect();
    if !names.contains("alpha") {
        bad.push("R6.ambiguous: `alpha` is ambiguous among visible rows and must be named in ambiguous_names".to_string());
    }
    if names.contains("gamma-ci") || names.contains("current") {
        bad.push("R6.ambiguous: only real ambiguity among visible rows (stale entries never count)".to_string());
    }
    let amb_text = serde_json::to_string(&v["ambiguous_names"]).unwrap();
    if [&a, &b, &c].iter().any(|l| amb_text.contains(&l.ws_str())) {
        bad.push("R6.ambiguous-paths: ambiguous_names does not re-list candidate workspaces (the rows already carry each address)".to_string());
    }

    // Stale history must not grow the default payload (guard).
    let with_stale = out.stdout.len();
    for p in &stale {
        std::fs::remove_file(p).unwrap();
    }
    let without = fx.cli(&a.ws, &["leaders", "--json"]).stdout.len();
    if with_stale.abs_diff(without) > 64 {
        bad.push(format!("R6.stale-growth: 40 hidden stale entries add at most a count to the default JSON; got {with_stale} vs {without} bytes"));
    }
    assert!(bad.is_empty(), "R6 violations:\n  - {}\n--- payload ---\n{v:#}", bad.join("\n  - "));
}

// ---------------------------------------------------------------------------
// R7: no tmux probes for unreachable history; one probe set per live socket
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn leaders_snr_r7_listing_does_not_spawn_tmux_per_stale_entry() {
    let fx = Fx::new("r7");
    let live = fx.live_leader("r7-live", "r7-live");

    // 60 dead receivers on the SAME live server (pane ids that do not exist there).
    for i in 0..60 {
        let ws = fx.workspace(&format!("r7-dead-{i}"));
        let session = format!("team-agent-leader-codex-r7dead-{i}");
        let r = Fx::receiver(Some(&live.socket), &format!("%{}", 9000 + i), Some(&session), Some(1), &uuid_for(&session));
        fx.seed(&ws, "r7-dead", Some(r.clone()), "alive");
        fx.register(&ws, "r7-dead", r);
    }
    // 60 receivers whose tmux socket file no longer exists.
    for i in 0..60 {
        let ws = fx.workspace(&format!("r7-nosrv-{i}"));
        let gone_socket = short_tmux_socket(&format!("r7-gone-{i}"));
        assert!(!gone_socket.exists());
        let session = format!("team-agent-leader-codex-r7nosrv-{i}");
        let r = Fx::receiver(Some(&gone_socket), "%0", Some(&session), Some(1), &uuid_for(&session));
        fx.seed(&ws, "r7-nosrv", Some(r.clone()), "alive");
        fx.register(&ws, "r7-nosrv", r);
    }
    // 60 deleted workspaces.
    for i in 0..60 {
        fx.gone_workspace_entry(&format!("r7-{i}"));
    }

    let shim_dir = fx.env.root().join("shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let log = fx.env.root().join("tmux-calls.log");
    let shim = shim_dir.join("tmux");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            fx.tmux.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", shim_dir.display(), std::env::var("PATH").unwrap_or_default());

    let out = fx.cli_env(&live.ws, &["leaders", "--json"], &[("PATH", path.as_str())]);
    let v = parse_json(&out, "--json (tmux shim)");
    assert_eq!(
        status_of(&v, &live.ws, &live.team).as_deref(),
        Some("LIVE"),
        "R7 POSITIVE CONTROL: the live leader must be LIVE: {v:#}"
    );
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    let count = calls.lines().count();
    assert!(
        count <= 12,
        "R7: 1 live leader + 180 stale entries (60 dead panes on one live server, 60 missing sockets, 60 deleted workspaces) must cost at most 12 tmux invocations (one probe set per reachable socket; a missing socket file needs no tmux); got {count}. First calls:\n{}",
        calls.lines().take(20).collect::<Vec<_>>().join("\n")
    );
}

// ---------------------------------------------------------------------------
// R8: unit-test fixtures never write the ambient HOME registry
// ---------------------------------------------------------------------------

fn newest_mtime(dir: &Path) -> SystemTime {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|x| x.to_str()) == Some("rs") {
                if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
                    newest = newest.max(m);
                }
            }
        }
    }
    newest
}

/// The lib unit-test executable in this target's `deps/`. The `team-agent`
/// bin also lands there as `team_agent-<hash>`, so a candidate counts only if
/// it answers libtest's `--list`. It must be newer than every source file.
fn lib_unit_test_binary(sandbox: &Path) -> PathBuf {
    let deps = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let src_mtime = newest_mtime(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    let mut candidates: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(&deps)
        .unwrap()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.strip_prefix("team_agent-").is_some_and(|h| !h.contains('.'))
                && e.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    candidates.sort();
    let libtest = candidates.into_iter().rev().find(|(_, path)| {
        Command::new(path)
            .args(["--list", "--format", "terse", "leader::"])
            .current_dir(sandbox)
            .env_clear()
            .env("HOME", sandbox)
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.ends_with(": test")))
    });
    match libtest {
        Some((mtime, path)) if mtime >= src_mtime => path,
        other => panic!(
            "R8 HARNESS (not a product verdict): no lib unit-test binary newer than crates/team-agent/src in {} (found {other:?}). Run the suite with: cargo test -p team-agent --locked --lib --test leaders_snr_red -- leaders_snr --test-threads=1",
            deps.display()
        ),
    }
}

#[test]
#[serial(env)]
fn leaders_snr_r8_unit_test_fixtures_never_write_the_ambient_home_registry() {
    let fx = Fx::new("r8");
    let sentinel = fx.env.root().join("sentinel");
    for d in ["home", "tmux", "tmp", "probe"] {
        std::fs::create_dir_all(sentinel.join(d)).unwrap();
    }
    let bin = lib_unit_test_binary(&sentinel.join("probe"));
    // The leaking modules found on 8be2b7dec: leader::* (p2leader, dual,
    // app_attach, exec-bootstrap, multi-leader-persist, pi-leader-native-binding,
    // current-pane-pre-exec, launch-no-steal) and cli::tests::leader_watch.
    let out = Command::new(&bin)
        .args(["leader::", "cli::tests::leader_watch", "--test-threads=1"])
        .current_dir(sentinel.join("tmp"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", sentinel.join("home"))
        .env("TMUX_TMPDIR", sentinel.join("tmux"))
        .env("TMPDIR", format!("{}/", sentinel.join("tmp").display()))
        .env("USER", std::env::var("USER").unwrap_or_else(|_| "tester".into()))
        .output()
        .expect("run lib unit tests");
    let log = String::from_utf8_lossy(&out.stdout).to_string();
    let ran: usize = log
        .lines()
        .filter_map(|l| l.strip_prefix("running ")?.strip_suffix(" tests")?.parse::<usize>().ok())
        .sum();
    assert!(ran >= 100, "R8 HARNESS: expected >=100 unit tests under the filters, ran {ran}:\n{}", text(&out));
    let leaked: Vec<String> = std::fs::read_dir(sentinel.join("home/.team-agent/leaders"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".json"))
        .collect();
    let workspaces: BTreeSet<String> = leaked
        .iter()
        .filter_map(|n| std::fs::read_to_string(sentinel.join("home/.team-agent/leaders").join(n)).ok())
        .filter_map(|t| serde_json::from_str::<Value>(&t).ok())
        .filter_map(|v| v["workspace"].as_str().map(|w| w.rsplit('/').next().unwrap_or(w).to_string()))
        .collect();
    assert!(
        leaked.is_empty(),
        "R8: {ran} unit tests ran with HOME=<sentinel>; they wrote {} registry entries into the ambient HOME registry. Every fixture must enter its own HOME. Leaked workspaces: {workspaces:#?}",
        leaked.len()
    );
}

// ---------------------------------------------------------------------------
// R9: --workspace / -w filter, and help matches accepted argv (D5)
// ---------------------------------------------------------------------------

fn unknown_option(out: &Output) -> bool {
    let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).to_lowercase();
    all.contains("unknown option") || all.contains("unrecognized") || all.contains("unexpected argument")
}

fn live_set(v: &Value) -> BTreeSet<(String, String)> {
    rows(v)
        .iter()
        .filter(|r| r["status"] == "LIVE")
        .map(|r| (r["workspace"].as_str().unwrap_or("").to_string(), r["team_key"].as_str().unwrap_or("").to_string()))
        .collect()
}

#[test]
#[serial(env)]
fn leaders_snr_r9_workspace_filter_scopes_rows_and_ambiguity() {
    let fx = Fx::new("r9");
    let a = fx.live_leader("r9-a", "alpha");
    let b_socket = fx.server("r9-b");
    let b_ws = fx.workspace("r9-b");
    let b1 = fx.live_leader_in(&b_ws, "alpha", &b_socket);
    let b2 = fx.live_leader_in(&b_ws, "beta-ops", &b_socket);
    let elsewhere = fx.workspace("r9-elsewhere");

    let a_only: BTreeSet<_> = [key(&a.ws, "alpha")].into_iter().collect();
    let b_only: BTreeSet<_> = [key(&b_ws, "alpha"), key(&b_ws, "beta-ops")].into_iter().collect();

    let a_ws = a.ws_str();
    let out = fx.cli(&elsewhere, &["leaders", "--workspace", &a_ws, "--json"]);
    assert!(!unknown_option(&out), "R9: `leaders --workspace PATH` must be accepted:\n{}", text(&out));
    let v = parse_json(&out, "--workspace A --json");
    assert_eq!(live_set(&v), a_only, "R9: --workspace A lists only A's leaders: {v:#}");
    let names: Vec<String> = v["ambiguous_names"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|i| i.as_str().or_else(|| i["name"].as_str()).map(str::to_string))
        .collect();
    assert!(!names.iter().any(|n| n == "alpha"), "R9/D3: ambiguity is computed among visible rows only: {v:#}");

    let b_ws_s = b_ws.display().to_string();
    let v = parse_json(&fx.cli(&elsewhere, &["leaders", "-w", &b_ws_s, "--json"]), "-w B --json");
    assert_eq!(live_set(&v), b_only, "R9: -w is the short form of --workspace: {v:#}");

    let v = parse_json(&fx.cli(&a.ws, &["leaders", "--workspace", ".", "--json"]), "--workspace . --json");
    assert_eq!(live_set(&v), a_only, "R9: a relative --workspace resolves against the cwd: {v:#}");

    let human = fx.cli(&elsewhere, &["leaders", "--workspace", &b_ws_s]);
    let h = String::from_utf8_lossy(&human.stdout).to_string();
    // Two live leaders in one workspace: each line ends with the command that reaches that leader (M66).
    let command = |l: &Leader| format!("team-agent send leader 'message' --workspace '{}' --team '{}'", l.ws_str(), l.team);
    assert!(
        [&b1, &b2].iter().all(|l| h.lines().filter(|line| line.ends_with(&command(l))).count() == 1) && !h.contains(&a.ws_str()),
        "R9: the human view honours --workspace:\n{}",
        text(&human)
    );
}

#[test]
#[serial(env)]
fn leaders_snr_r9b_every_option_in_leaders_help_is_accepted() {
    let fx = Fx::new("r9b");
    let a = fx.live_leader("r9b-a", "alpha");
    let help = fx.cli(&a.ws, &["leaders", "--help"]);
    let help_text = format!("{}{}", String::from_utf8_lossy(&help.stdout), String::from_utf8_lossy(&help.stderr));
    assert!(help_text.contains("--workspace"), "R9b: leaders --help documents --workspace:\n{help_text}");

    let mut flags = BTreeSet::new();
    let bytes: Vec<char> = help_text.chars().collect();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == '-' && bytes[i + 1] == '-' && bytes[i + 2].is_ascii_lowercase() && (i == 0 || !bytes[i - 1].is_alphanumeric() && bytes[i - 1] != '-') {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_lowercase() || bytes[j] == '-') {
                j += 1;
            }
            flags.insert(bytes[i..j].iter().collect::<String>().trim_end_matches('-').to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    flags.remove("--help");
    assert!(!flags.is_empty(), "R9b: no options found in help:\n{help_text}");

    let ws = a.ws_str();
    let mut rejected = Vec::new();
    for flag in &flags {
        let bare = fx.cli(&a.ws, &["leaders", flag, "--json"]);
        let valued = fx.cli(&a.ws, &["leaders", flag, if flag == "--workspace" { ws.as_str() } else { "alpha" }, "--json"]);
        if unknown_option(&bare) && unknown_option(&valued) {
            rejected.push(format!("{flag}: {}", String::from_utf8_lossy(&valued.stderr).trim()));
        }
    }
    assert!(
        rejected.is_empty(),
        "R9b: `leaders --help` advertises options that `leaders` rejects as unknown. Accept them or remove them from the help:\n{}\n--- help ---\n{help_text}",
        rejected.join("\n")
    );
}

// ---------------------------------------------------------------------------
// R10/R11 (HF-1, #571): rows say how the provider was decided and show the
// pane command; empty views name claim-leader.
// ---------------------------------------------------------------------------

const ROW_FIELDS: [&str; 10] = [
    "pane_id", "provider", "provider_attribution", "pane_current_command", "leader_session_uuid",
    "tmux_endpoint", "workspace", "team_key", "status", "send_hint",
];

fn row_keys(row: &Value) -> BTreeSet<String> {
    row.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
}

#[test]
#[serial(env)]
fn leaders_snr_r10_rows_carry_provider_attribution_and_pane_current_command_from_the_receiver() {
    let fx = Fx::new("r10");
    let attributed = fx.live_leader_with("r10-attributed", "current",
        json!({"provider_attribution": "attributed", "pane_current_command": "node"}));
    let generic = fx.live_leader_with("r10-generic", "current",
        json!({"provider": "claude", "provider_attribution": "generic_external_cli", "pane_current_command": "aider"}));
    // A receiver recorded before HF-1: neither field.
    let legacy = fx.live_leader("r10-legacy", "current");
    // A stopped team keeps its row in --all as STALE.
    let stopped = fx.live_leader_with("r10-stopped", "current",
        json!({"provider": "claude", "provider_attribution": "generic_external_cli", "pane_current_command": "bash"}));
    let receiver = team_agent::state::persist::load_runtime_state(&stopped.ws).unwrap()["teams"]["current"]["leader_receiver"].clone();
    fx.seed(&stopped.ws, "current", Some(receiver), "shutdown");
    // An unreadable registry entry.
    let registry_dir = fx.env.home().join(".team-agent/leaders");
    std::fs::write(registry_dir.join("0123456789ab__broken.json"), b"{not json").unwrap();

    let all = fx.json(&legacy.ws, &["leaders", "--all", "--json"]);
    let rows = rows(&all);
    let expected: BTreeSet<String> = ROW_FIELDS.iter().map(|k| k.to_string()).collect();
    for (leader, attribution, command) in [
        (&attributed, json!("attributed"), json!("node")),
        (&generic, json!("generic_external_cli"), json!("aider")),
        (&legacy, Value::Null, Value::Null),
    ] {
        let row = row_for(&rows, &leader.ws, &leader.team)
            .unwrap_or_else(|| panic!("R10 fixture: {} is listed: {all:#}", leader.address()));
        assert_eq!(row["status"], json!("LIVE"), "R10 POSITIVE CONTROL: {} is LIVE: {row:#}", leader.address());
        assert_eq!(
            row_keys(row), expected,
            "leaders L2 + each-live-leader L2 (#571): a LIVE row is exactly the fixed field table {ROW_FIELDS:?} (provider_attribution and pane_current_command always present, null when the receiver record has none): {row:#}"
        );
        assert_eq!(
            (&row["provider_attribution"], &row["pane_current_command"]), (&attribution, &command),
            "leaders L2 (#571): provider_attribution and pane_current_command are copied from the receiver record of {}: {row:#}",
            leader.address()
        );
    }
    let stale = row_for(&rows, &stopped.ws, &stopped.team).expect("R10 fixture: the stopped team is listed in --all");
    let mut stale_expected = expected.clone();
    stale_expected.insert("stale_reason".to_string());
    assert_eq!(
        (row_keys(stale), &stale["provider_attribution"], &stale["pane_current_command"]),
        (stale_expected, &json!("generic_external_cli"), &json!("bash")),
        "leaders L2 (#571): a STALE row adds only stale_reason and keeps the receiver's provider_attribution and pane_current_command: {stale:#}"
    );
    let unreadable = rows.iter().find(|row| row["stale_reason"] == json!("registry_entry_unreadable"))
        .unwrap_or_else(|| panic!("R10 fixture: the unreadable entry is listed in --all: {all:#}"));
    assert!(
        unreadable.get("provider_attribution") == Some(&Value::Null) && unreadable.get("pane_current_command") == Some(&Value::Null),
        "leaders L2 (#571): an unreadable entry carries provider_attribution and pane_current_command as null: {unreadable:#}"
    );
}

#[test]
#[serial(env)]
fn leaders_snr_r11_empty_views_name_claim_leader() {
    let fx = Fx::new("r11");
    let ws = fx.workspace("r11-empty");
    for (args, expected) in [
        (vec!["leaders"], "No live leaders. Run team-agent doctor --workspace . for the current team, or team-agent claim-leader from the leader's tmux pane."),
        (vec!["leaders", "--all"], "No registered leaders. Open a leader with team-agent pi, or run team-agent claim-leader from an agent CLI's tmux pane."),
    ] {
        let out = fx.cli(&ws, &args);
        assert_eq!(out.status.code(), Some(0), "R11: `{}` exits 0:\n{}", args.join(" "), text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(), expected,
            "leaders L2 (#571): the empty `{}` view prints exactly the hint that names claim-leader",
            args.join(" ")
        );
    }
}

// ---------------------------------------------------------------------------
// M32 companion: provider-exited shells are not LIVE, rows are grouped by
// terminal, temporary-directory workspaces are hidden by default.
// ---------------------------------------------------------------------------

/// A live pane whose foreground program is now a bare shell, registered in `ws` as the
/// leader of `team`; its receiver recorded `recorded` as the pane command when it bound.
fn shell_leader_in(fx: &Fx, ws: &Path, socket: &Path, team: &str, recorded: Option<&str>) -> Leader {
    shell_pane_leader_in(fx, ws, socket, team, recorded, "/bin/sh")
}

/// As `shell_leader_in`, with `program` as the pane's command line; tmux still names a shell.
fn shell_pane_leader_in(fx: &Fx, ws: &Path, socket: &Path, team: &str, recorded: Option<&str>, program: &str) -> Leader {
    let session = format!("team-agent-leader-codex-{team}-{}", next());
    let root = fx.env.root().display().to_string();
    let out = fx.tmux(
        socket,
        &["new-session", "-d", "-s", &session, "-c", &root, "-P", "-F", "#{pane_id} #{pane_pid}", program],
    );
    assert!(out.status.success(), "fixture: shell pane: {out:?}");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (pane, pid) = text.split_once(' ').expect("pane id and pid");
    let pid: u32 = pid.parse().expect("pane pid");
    fx.env.register_owned_pid(pid);
    // Wait until tmux reports a shell (sh, bash, zsh or fish) as the pane's program.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let cmd = fx.tmux(socket, &["display-message", "-p", "-t", pane, "#{pane_current_command}"]);
        let cmd = String::from_utf8_lossy(&cmd.stdout).trim().to_string();
        // tmux starts the command through its own `shell -c`, which must have made way for it.
        let args = Command::new("ps").args(["-o", "args=", "-p", &pid.to_string()]).output().expect("ps");
        let started = !String::from_utf8_lossy(&args.stdout).contains(" -c ");
        if started && matches!(cmd.as_str(), "sh" | "bash" | "zsh" | "fish") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "fixture: pane {pane} shows {cmd:?}, not a shell");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let uuid = uuid_for(&session);
    let mut receiver = Fx::receiver(Some(socket), pane, Some(&session), Some(pid), &uuid);
    if let Some(recorded) = recorded {
        receiver["pane_current_command"] = json!(recorded);
    }
    fx.seed(ws, team, Some(receiver.clone()), "alive");
    let registry = fx.register(ws, team, receiver);
    Leader { ws: ws.to_path_buf(), team: team.to_string(), socket: socket.to_path_buf(), pane: pane.to_string(), uuid, registry }
}

fn socket_terminal(l: &Leader) -> String {
    format!("{}:{}", l.socket.file_name().unwrap().to_string_lossy(), l.pane)
}

#[test]
#[serial(env)]
fn m32_d1_a_leader_whose_program_exited_to_a_bare_shell_is_stale_and_kept() {
    let fx = Fx::new("m32d1");
    let ws = fx.workspace("m32d1");
    let socket = fx.server("m32d1");
    let exited = shell_leader_in(&fx, &ws, &socket, "exited", Some("claude"));
    let all = fx.json(&ws, &["leaders", "--all", "--json", "--workspace", &ws.display().to_string()]);
    let row = row_for(&rows(&all), &ws, "exited").cloned().unwrap_or_else(|| panic!("no row: {all:#}"));
    assert_eq!(row["status"], "STALE", "{row:#}");
    assert_eq!(row["stale_reason"], "leader_provider_exited", "{row:#}");
    assert_eq!(row["send_hint"], "-", "{row:#}");
    let default = fx.json(&ws, &["leaders", "--json", "--workspace", &ws.display().to_string()]);
    assert!(row_for(&rows(&default), &ws, "exited").is_none(), "{default:#}");
    let prune = fx.json(&ws, &["leaders", "--prune", "--dry-run", "--json"]);
    assert!(!prune_set(&prune, "candidates").contains(&key(&ws, "exited")), "a provider exit is not proven retirement: {prune:#}");
    assert!(exited.registry.exists());
}

#[test]
#[serial(env)]
fn m32_d2_d3_a_shell_wrapping_a_live_program_is_live_and_an_idle_shell_is_provider_exited() {
    let fx = Fx::new("m32d2");
    let ws = fx.workspace("m32d2");
    let socket = fx.server("m32d2");
    let wrapper = fx.env.root().join("bin/wrapper");
    std::fs::write(&wrapper, format!("#!/bin/bash\n'{}'\nexit 0\n", fx.stub.display())).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let wrapper = format!("exec /bin/bash '{}'", wrapper.display());
    for (recorded, name) in [(Some("bash"), "recorded"), (None, "unrecorded")] {
        shell_pane_leader_in(&fx, &ws, &socket, &format!("wrapped-{name}"), recorded, &wrapper);
        shell_leader_in(&fx, &ws, &socket, &format!("idle-{name}"), recorded);
    }
    let v = fx.json(&ws, &["leaders", "--all", "--json", "--workspace", &ws.display().to_string()]);
    let verdict = |team: &str| {
        let row = row_for(&rows(&v), &ws, team).cloned().unwrap_or_else(|| panic!("{team}: {v:#}"));
        (row["status"].clone(), row["stale_reason"].clone())
    };
    for name in ["recorded", "unrecorded"] {
        assert_eq!(verdict(&format!("wrapped-{name}")), (json!("LIVE"), Value::Null), "a wrapped live program: {v:#}");
    }
    for name in ["recorded", "unrecorded"] {
        assert_eq!(verdict(&format!("idle-{name}")), (json!("STALE"), json!("leader_provider_exited")), "an idle shell: {v:#}");
    }
}

#[test]
#[serial(env)]
fn m32_d4_d5_rows_carry_their_terminal_and_one_terminals_registrations_sit_together() {
    let fx = Fx::new("m32d4");
    let ws = fx.workspace("m32d4");
    let socket = fx.server("m32d4");
    let a = fx.live_leader_in(&ws, "a-first", &socket);
    // A second team bound to the very same pane (one leader terminal leads two teams).
    let receiver = team_agent::state::persist::load_runtime_state(&ws).unwrap()["teams"]["a-first"]["leader_receiver"].clone();
    fx.seed(&ws, "z-second", Some(receiver.clone()), "alive");
    fx.register(&ws, "z-second", receiver);
    let other_ws = fx.workspace("m32d4-m");
    let b = fx.live_leader_in(&other_ws, "m-middle", &socket);
    let out = fx.cli(&ws, &["leaders", "--all"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines[0], "status\tterminal\taddress", "{stdout}");
    let terminal = |line: &str| line.split('\t').nth(1).unwrap_or_default().to_string();
    let index = |team: &str| lines.iter().position(|l| l.contains(&format!("::{team}/leader"))).unwrap_or_else(|| panic!("{team}: {stdout}"));
    let (first, middle) = (index("a-first"), index("m-middle"));
    assert_eq!(terminal(lines[middle]), socket_terminal(&b), "{stdout}");
    assert!(lines[middle].ends_with("::m-middle/leader"), "one team adds nothing to the row: {stdout}");
    // One live conversation is one row, which says how many more teams it leads (M75).
    assert_eq!(lines[first], format!("LIVE\t{}\t{}\t+1 teams", socket_terminal(&a), a.address()), "{stdout}");
    assert_eq!(lines.len(), 3, "a header and one row per leader: {stdout}");
    // An unreadable registry file has no terminal.
    let bad = fx.env.home().join(".team-agent/leaders/broken.json");
    std::fs::write(&bad, b"{").unwrap();
    let stale = fx.cli(&ws, &["leaders", "--stale"]);
    let stale = String::from_utf8_lossy(&stale.stdout).to_string();
    assert!(
        stale.lines().any(|l| l.starts_with("STALE\t-\t") && l.ends_with("broken.json (registry_entry_unreadable)")),
        "{stale}"
    );
    assert!(bad.exists());
    assert_eq!(stale.lines().next(), Some("status\tterminal\taddress"), "{stale}");
}

#[test]
#[serial(env)]
fn m32_d6_temporary_directory_workspaces_are_hidden_by_default_only() {
    let fx = Fx::new("m32d6");
    let tmp = fx.env.root().join("tmpzone");
    std::fs::create_dir_all(&tmp).unwrap();
    let tmp = std::fs::canonicalize(tmp).unwrap();
    let scratch = tmp.join("scratch-ws");
    std::fs::create_dir_all(&scratch).unwrap();
    let socket = fx.server("m32d6");
    let hidden = fx.live_leader_in(&scratch, "scratch", &socket);
    let kept_ws = fx.workspace("m32d6-kept");
    let kept = fx.live_leader_in(&kept_ws, "kept", &socket);
    let env = [("TMPDIR", tmp.to_str().unwrap())];
    let human = fx.cli_env(&kept_ws, &["leaders"], &env);
    let stdout = String::from_utf8_lossy(&human.stdout).to_string();
    assert!(human.status.success(), "{}", text(&human));
    // The only live leader of its workspace is shown as that directory (M66).
    assert!(stdout.lines().any(|l| l == kept.ws_str()), "{stdout}");
    assert!(!stdout.contains(&hidden.ws_str()), "{stdout}");
    assert!(stdout.lines().any(|l| l == "hidden 1 temporary-workspace entries; use --all to view"), "{stdout}");
    let json_default = parse_json(&fx.cli_env(&kept_ws, &["leaders", "--json"], &env), "--json");
    assert!(row_for(&rows(&json_default), &scratch, "scratch").is_none(), "{json_default:#}");
    let all = parse_json(&fx.cli_env(&kept_ws, &["leaders", "--all", "--json"], &env), "--all --json");
    assert_eq!(status_of(&all, &scratch, "scratch").as_deref(), Some("LIVE"), "{all:#}");
    let scoped = parse_json(
        &fx.cli_env(&kept_ws, &["leaders", "--json", "--workspace", &scratch.display().to_string()], &env),
        "--workspace scratch",
    );
    assert_eq!(status_of(&scoped, &scratch, "scratch").as_deref(), Some("LIVE"), "{scoped:#}");
}
