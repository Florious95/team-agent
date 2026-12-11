//! A team start that would create a team beside a sibling holding captured sessions is refused
//! before anything is written, unless `--fresh-roster` is given. A sibling is another team whose
//! recorded roster folder is the same physical folder (symlinked spellings included); a captured
//! seat is an agent row with a non-empty `session_id`. `--dry-run` gives the same answer, so every
//! check here uses it and never launches a provider.
//!
//! Each sibling's `owner` is judged against the leader that is starting (its pane and owner uuid):
//! `same_leader` when the sibling's owner is the starter; otherwise `another_live_leader` when that
//! owner is the recorded receiver of a leader-registry entry that reads LIVE, whatever team the
//! entry is keyed by; otherwise `none`.
//!
//! A managed leader that leads no team here (another leader claimed its team) still reaches this
//! check when it names the new team with `--team`; without `--team` it is refused for its scope.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};

const SID: &str = "11111111-2222-4333-8444-555555555555";

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl Workspace {
    /// Roster folder `.team/current` (seat alpha), the symlink `.team/cur-link` to it, and a second
    /// folder `.team/other`. `research` records `research_dir`; its alpha holds `session` if given.
    fn new(tag: &str, research_dir: &str, session: Option<&str>, extra: Value) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!(
            "ta-roster-start-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(raw.join(".team/runtime")).unwrap();
        let root = raw.canonicalize().unwrap();
        for folder in ["current", "other"] {
            let dir = root.join(".team").join(folder);
            std::fs::create_dir_all(dir.join("agents")).unwrap();
            std::fs::write(dir.join("TEAM.md"), format!("---\nname: {folder}\n---\nTeam.\n")).unwrap();
            std::fs::write(
                dir.join("agents/alpha.md"),
                "---\nname: alpha\nrole: alpha\nprovider: claude\nmodel: claude-haiku-5-5\n---\nWork.\n",
            )
            .unwrap();
        }
        std::os::unix::fs::symlink("current", root.join(".team/cur-link")).unwrap();
        let mut alpha = json!({"owner_team_id": "research", "status": "stopped", "provider": "claude"});
        if let Some(session) = session {
            alpha["session_id"] = json!(session);
        }
        let mut teams = json!({
            "research": {"team_key": "research", "team_id": "research", "team_dir": root.join(research_dir),
                         "workspace": root, "status": "stopped", "session_name": "team-x-research",
                         "agents": {"alpha": alpha}}
        });
        for (key, value) in extra.as_object().unwrap() {
            teams[key] = value.clone();
        }
        let state = json!({"active_team_key": "research", "teams": teams});
        std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        Self(root)
    }
    fn roster(&self) -> String {
        self.0.join(".team/current").to_string_lossy().into_owned()
    }
    fn run(&self, args: &[&str]) -> Output {
        self.run_as(args, &[])
    }
    /// `run` from a calling leader: `caller` adds that leader's pane and owner uuid variables.
    fn run_as(&self, args: &[&str], caller: &[(&str, &str)]) -> Output {
        // Hermetic: nothing is inherited but the toolchain basics; HOME and cwd are the workspace.
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear();
        for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.envs(caller.iter().copied());
        command.env("HOME", &self.0).current_dir(&self.0)
            .args(args).arg("--workspace").arg(&self.0).output().unwrap()
    }
    fn edit_state(&self, edit: impl FnOnce(&mut Value)) {
        let path = self.0.join(".team/runtime/state.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edit(&mut state);
        std::fs::write(path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }
    /// A leader-registry entry (under this workspace's HOME) for `team`, whose recorded receiver
    /// is that team's `leader_receiver`. With an app-server receiver it reads LIVE without a pane.
    fn register_leader(&self, team: &str) {
        let dir = self.0.join(".team-agent/leaders");
        std::fs::create_dir_all(&dir).unwrap();
        let entry = json!({
            "schema_version": 1, "delivery_name": team, "qualified_name": format!("ws/{team}"),
            "stable_qualified_name": format!("fixture/{team}"), "aliases": [], "workspace": self.0,
            "workspace_hash": "fixture", "workspace_short": "ws", "team_key": team,
            "transport_kind": "codex_app_server", "channel": {}, "owner_epoch": 1,
            "attached_at": "2026-12-10T00:00:00Z", "updated_at": "2026-12-10T00:00:00Z",
            "source": "fixture", "status": "attached"
        });
        std::fs::write(dir.join(format!("fixture__{team}.json")), serde_json::to_vec_pretty(&entry).unwrap()).unwrap();
    }
    /// Every file under `.team/runtime` with its bytes, to prove a refusal wrote nothing.
    fn runtime_files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.0.join(".team/runtime"), &mut out);
        out.sort();
        out
    }
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!("JSON receipt: {error}: stdout={} stderr={}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
    })
}

fn texts(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_owned)).collect()
}

fn assert_refused(ws: &Workspace, from: &str) {
    let before = ws.runtime_files();
    let output = ws.run(&["start", "--from", from, "--team", "beta", "--dry-run", "--json"]);
    let receipt = json_of(&output);
    assert_eq!(
        (output.status.code(), receipt["ok"].clone(), receipt["reason"].clone(), receipt["current_state"].clone()),
        (Some(1), json!(false), json!("roster_shared_with_captured_sibling"), json!("unchanged")),
        "creating team beta from {from} beside research (captured seat alpha on the same folder) is refused: {receipt}"
    );
    assert_eq!(
        receipt["siblings"],
        json!([{"team": "research", "roster": ws.roster(), "owner": "none", "seats": [{"agent": "alpha", "session_id": SID}]}]),
        "siblings name the team, its physical roster folder, its owner and its captured seats: {receipt}"
    );
    let actions = texts(&receipt["next_actions"]);
    assert!(actions.iter().any(|action| action.contains("team-agent restart --team research")), "resume the sibling: {actions:?}");
    let last = actions.last().cloned().unwrap_or_default();
    assert!(
        last.contains("team-agent start") && last.contains("--fresh-roster"),
        "the last next step repeats this start with --fresh-roster: {actions:?}"
    );
    assert_eq!(ws.runtime_files(), before, "a refused start writes nothing under the runtime folder");
}

#[test]
fn r_creation_beside_a_captured_sibling_is_refused_before_any_write() {
    let ws = Workspace::new("refuse", ".team/current", Some(SID), json!({}));
    assert_refused(&ws, ".team/current");
}

#[test]
fn r_sibling_recorded_through_a_symlink_is_the_same_folder() {
    let ws = Workspace::new("recorded-link", ".team/cur-link", Some(SID), json!({}));
    assert_refused(&ws, ".team/current");
}

#[test]
fn r_start_given_through_a_symlink_is_the_same_folder() {
    let ws = Workspace::new("given-link", ".team/current", Some(SID), json!({}));
    assert_refused(&ws, ".team/cur-link");
}

#[test]
fn r_leader_only_registration_of_the_new_key_still_takes_the_refusal() {
    let bootstrap = json!({"beta": {"team_key": "beta", "agents": {}, "status": "alive",
        "team_owner": {"pane_id": "%9"}, "leader_receiver": {"pane_id": "%9", "status": "attached"}}});
    let ws = Workspace::new("bootstrap", ".team/current", Some(SID), bootstrap);
    assert_refused(&ws, ".team/current");
}

#[test]
fn r_human_refusal_names_the_folder_the_sibling_and_its_seats() {
    let ws = Workspace::new("human", ".team/current", Some(SID), json!({}));
    let output = ws.run(&["start", "--from", ".team/current", "--team", "beta", "--dry-run"]);
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    let first = text.lines().find(|line| !line.trim().is_empty()).unwrap_or_default();
    assert!(
        output.status.code() == Some(1)
            && first.starts_with("Blocked: roster folder ")
            && first.contains("is also the roster of team research, whose seats alpha hold captured sessions"),
        "human refusal (exit 1) begins with the Blocked line; got exit {:?}:\n{text}",
        output.status.code()
    );
}

#[test]
fn r_fresh_roster_lets_the_creation_proceed() {
    let ws = Workspace::new("fresh", ".team/current", Some(SID), json!({}));
    let before = ws.runtime_files();
    let output = ws.run(&["start", "--from", ".team/current", "--team", "beta", "--fresh-roster", "--dry-run", "--json"]);
    let receipt = json_of(&output);
    assert!(
        output.status.success() && receipt["ok"] == json!(true) && receipt.get("siblings").is_none(),
        "--fresh-roster plans the creation as today: exit {:?} {receipt}",
        output.status.code()
    );
    assert_eq!(ws.runtime_files(), before, "the sibling's records stay byte-identical");
}

#[test]
fn g_sibling_without_captured_seats_does_not_block_creation() {
    let ws = Workspace::new("uncaptured", ".team/current", None, json!({}));
    let output = ws.run(&["start", "--from", ".team/current", "--team", "beta", "--dry-run", "--json"]);
    let receipt = json_of(&output);
    assert!(output.status.success() && receipt["ok"] == json!(true), "no captured seat, no refusal: {receipt}");
}

#[test]
fn g_captured_team_on_another_folder_does_not_block_creation() {
    let ws = Workspace::new("other-folder", ".team/other", Some(SID), json!({}));
    let output = ws.run(&["start", "--from", ".team/current", "--team", "beta", "--dry-run", "--json"]);
    let receipt = json_of(&output);
    assert!(output.status.success() && receipt["ok"] == json!(true), "a different folder is unrelated: {receipt}");
}

#[test]
fn g_fresh_roster_is_a_usage_error_outside_team_start() {
    let ws = Workspace::new("flag-scope", ".team/current", Some(SID), json!({}));
    for args in [&["status", "--fresh-roster"][..], &["stop", "--team", "research", "--fresh-roster"][..]] {
        let output = ws.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?} refuses --fresh-roster as a usage error: {}", String::from_utf8_lossy(&output.stderr));
    }
}

// Ownership at start is judged against the leader that is starting: the team being created has
// no owner yet. Leader A is pane %7 with owner uuid UA; leader B is pane %8 with UB.
const UA: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const UB: &str = "bbbbbbbb-0000-4000-8000-00000000000b";

fn leader_a() -> [(&'static str, &'static str); 2] {
    [("TMUX_PANE", "%7"), ("TEAM_AGENT_LEADER_SESSION_UUID", UA)]
}

fn owner(pane: &str, uuid: &str) -> Value {
    json!({"pane_id": pane, "leader_session_uuid": uuid, "provider": "claude_code", "owner_epoch": 1})
}

/// An attached app-server receiver for `pane`/`uuid`: its registry entry reads LIVE.
fn live_receiver(pane: &str, uuid: &str) -> Value {
    json!({"transport_kind": "codex_app_server", "status": "attached", "owner_epoch": 1,
           "pane_id": pane, "leader_session_uuid": uuid})
}

/// Leader A as `team-agent claude` launches it: its pane environment also names its provider, its
/// launch team and this workspace.
fn managed_leader_a(workspace: &str) -> [(&'static str, &str); 5] {
    [("TMUX_PANE", "%7"), ("TEAM_AGENT_LEADER_SESSION_UUID", UA), ("TEAM_AGENT_LEADER_PROVIDER", "claude_code"),
     ("TEAM_AGENT_TEAM_ID", "leader-aaaaaaaa0000400a"), ("TEAM_AGENT_WORKSPACE", workspace)]
}

fn start_as_leader_a(ws: &Workspace) -> (Value, Vec<String>) {
    start_as(ws, &leader_a())
}

/// A leader starts team beta from `.team/current`; returns the refusal and asserts the parts
/// that do not depend on ownership.
fn start_as(ws: &Workspace, caller: &[(&str, &str)]) -> (Value, Vec<String>) {
    let before = ws.runtime_files();
    let output = ws.run_as(&["start", "--from", ".team/current", "--team", "beta", "--dry-run", "--json"], caller);
    let receipt = json_of(&output);
    assert_eq!(
        (output.status.code(), receipt["ok"].clone(), receipt["reason"].clone()),
        (Some(1), json!(false), json!("roster_shared_with_captured_sibling")),
        "leader A creating beta beside research is refused: {receipt}"
    );
    assert_eq!(ws.runtime_files(), before, "a refused start writes nothing under the runtime folder");
    let actions = texts(&receipt["next_actions"]);
    let last = actions.last().cloned().unwrap_or_default();
    assert!(last.contains("team-agent start") && last.contains("--fresh-roster"), "the --fresh-roster start is last: {actions:?}");
    (receipt, actions)
}

#[test]
fn r_start_by_the_siblings_own_leader_names_same_leader_and_offers_its_restart() {
    // research is leader A's live team: its owner and its LIVE registry receiver are A.
    let ws = Workspace::new("same-leader", ".team/current", Some(SID), json!({}));
    ws.edit_state(|state| {
        let research = &mut state["teams"]["research"];
        research["status"] = json!("alive");
        research["owner_epoch"] = json!(1);
        research["team_owner"] = owner("%7", UA);
        research["leader_receiver"] = live_receiver("%7", UA);
    });
    ws.register_leader("research");
    let (receipt, actions) = start_as_leader_a(&ws);
    assert_eq!(
        receipt["siblings"][0]["owner"], json!("same_leader"),
        "the sibling's owner has the starter's pane and owner uuid, so it is the same leader, even though \
         that leader's own registry entry is keyed research and reads LIVE: {receipt}"
    );
    assert!(
        actions.iter().any(|action| action.contains("team-agent restart --team research")),
        "the same leader is offered the restart of its own captured team: {actions:?}"
    );
}

#[test]
fn r_start_beside_a_team_owned_by_another_live_leader_offers_only_the_fresh_roster_start() {
    // research belongs to leader B, whose LIVE registry entry is for its own team bteam.
    let bteam = json!({"bteam": {"team_key": "bteam", "agents": {}, "status": "alive", "owner_epoch": 1,
        "team_owner": owner("%8", UB), "leader_receiver": live_receiver("%8", UB)}});
    let ws = Workspace::new("other-live", ".team/current", Some(SID), bteam);
    ws.edit_state(|state| state["teams"]["research"]["team_owner"] = owner("%8", UB));
    ws.register_leader("bteam");
    let (receipt, actions) = start_as_leader_a(&ws);
    assert_eq!(
        receipt["siblings"][0]["owner"], json!("another_live_leader"),
        "research's owner is leader B, which reads LIVE through its own registry entry; the entry's \
         team key plays no part: {receipt}"
    );
    assert!(
        actions.len() == 1 && !actions.iter().any(|action| action.contains("--team research")),
        "a team of another live leader never appears in a --team or restart step; only the \
         --fresh-roster start is offered: {actions:?}"
    );
}

#[test]
fn g_start_beside_a_team_owned_by_a_leader_that_is_not_live_reads_none() {
    let ws = Workspace::new("not-live", ".team/current", Some(SID), json!({}));
    ws.edit_state(|state| state["teams"]["research"]["team_owner"] = owner("%8", UB));
    let (receipt, actions) = start_as_leader_a(&ws);
    assert_eq!(receipt["siblings"][0]["owner"], json!("none"), "neither the starter nor a LIVE leader: {receipt}");
    assert!(actions.iter().any(|action| action.contains("team-agent restart --team research")), "{actions:?}");
}

#[test]
fn g_start_beside_a_team_whose_own_live_receiver_is_another_leader_reads_another_live_leader() {
    let ws = Workspace::new("own-live", ".team/current", Some(SID), json!({}));
    ws.edit_state(|state| {
        let research = &mut state["teams"]["research"];
        research["status"] = json!("alive");
        research["owner_epoch"] = json!(1);
        research["team_owner"] = owner("%8", UB);
        research["leader_receiver"] = live_receiver("%8", UB);
    });
    ws.register_leader("research");
    let (receipt, actions) = start_as_leader_a(&ws);
    assert_eq!(receipt["siblings"][0]["owner"], json!("another_live_leader"), "{receipt}");
    assert_eq!(actions.len(), 1, "only the --fresh-roster start: {actions:?}");
}

/// Leader A leads no team here: research, which A started, was claimed with `--confirm` by leader
/// B, whose LIVE registry entry now records research's receiver. No team's leader entry is A's.
fn research_claimed_from_leader_a(tag: &str) -> Workspace {
    let ws = Workspace::new(tag, ".team/current", Some(SID), json!({}));
    ws.edit_state(|state| {
        let research = &mut state["teams"]["research"];
        research["status"] = json!("alive");
        research["owner_epoch"] = json!(2);
        research["team_owner"] = owner("%8", UB);
        research["leader_receiver"] = live_receiver("%8", UB);
    });
    ws.register_leader("research");
    ws
}

#[test]
fn r_a_leader_whose_team_another_leader_claimed_still_gets_the_same_roster_refusal() {
    let ws = research_claimed_from_leader_a("claimed-refusal");
    let workspace = ws.0.to_string_lossy().into_owned();
    let (receipt, actions) = start_as(&ws, &managed_leader_a(&workspace));
    assert_eq!(
        receipt["siblings"][0]["owner"], json!("another_live_leader"),
        "an explicit --team from a leader that leads no team goes on to the same-roster check, which \
         names research's live new owner: {receipt}"
    );
    assert_eq!(actions.len(), 1, "only the --fresh-roster start: {actions:?}");
}

#[test]
fn r_a_leader_whose_team_another_leader_claimed_creates_the_team_with_fresh_roster() {
    let ws = research_claimed_from_leader_a("claimed-fresh");
    let workspace = ws.0.to_string_lossy().into_owned();
    let before = ws.runtime_files();
    let output = ws.run_as(
        &["start", "--from", ".team/current", "--team", "beta", "--fresh-roster", "--dry-run", "--json"],
        &managed_leader_a(&workspace),
    );
    let receipt = json_of(&output);
    assert!(
        output.status.success() && receipt["ok"] == json!(true) && receipt.get("siblings").is_none(),
        "the explicit --team is not refused for the caller's scope, and --fresh-roster plans the creation: \
         exit {:?} {receipt}",
        output.status.code()
    );
    assert_eq!(ws.runtime_files(), before, "research's records stay byte-identical");
}

#[test]
fn g_an_unscoped_start_from_a_leader_that_leads_no_team_is_still_refused_for_its_scope() {
    let ws = research_claimed_from_leader_a("claimed-unscoped");
    let workspace = ws.0.to_string_lossy().into_owned();
    let before = ws.runtime_files();
    for args in [&["start", "--from", ".team/current", "--dry-run", "--json"][..], &["start", "--dry-run", "--json"][..]] {
        let output = ws.run_as(args, &managed_leader_a(&workspace));
        let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(
            !output.status.success() && text.contains("leader scope could not be verified; no team selected"),
            "{args:?} without --team never falls back to another team: exit {:?}\n{text}",
            output.status.code()
        );
    }
    assert_eq!(ws.runtime_files(), before, "a refused start writes nothing under the runtime folder");
}
