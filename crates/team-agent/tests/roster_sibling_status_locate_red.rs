//! Teams that share one roster folder are recognised and shown. Status answers with the selected
//! `team_key`, every sibling team in `shares_roster_with`, and a `sibling_warning` naming only
//! siblings that hold captured seats; locate lists every roster folder recorded by two or more teams
//! in `shared_rosters`. Folders compare by physical path, so a symlinked spelling is the same folder.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const SID: &str = "11111111-2222-4333-8444-555555555555";

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl Workspace {
    /// `current` (roster `.team/current`, seat alpha with a captured session) and `research`
    /// (roster recorded through the symlink `.team/cur-link`, seat alpha with no session), plus
    /// `other` on its own folder and a leader-only registration without a roster folder.
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!(
            "ta-roster-sib-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(raw.join(".team/runtime")).unwrap();
        let root = raw.canonicalize().unwrap();
        for folder in ["current", "other"] {
            std::fs::create_dir_all(root.join(".team").join(folder).join("agents")).unwrap();
            std::fs::write(root.join(".team").join(folder).join("TEAM.md"), format!("---\nname: {folder}\n---\nTeam.\n")).unwrap();
        }
        std::os::unix::fs::symlink("current", root.join(".team/cur-link")).unwrap();
        let team = |key: &str, dir: &Path, agent: Value| {
            json!({"team_key": key, "team_id": key, "team_dir": dir, "workspace": root, "status": "stopped",
                   "session_name": format!("team-x-{key}"), "agents": {"alpha": agent}})
        };
        let state = json!({
            "active_team_key": "current",
            "teams": {
                "current": team("current", &root.join(".team/current"),
                    json!({"owner_team_id": "current", "status": "stopped", "provider": "claude", "session_id": SID})),
                "research": team("research", &root.join(".team/cur-link"),
                    json!({"owner_team_id": "research", "status": "stopped", "provider": "claude"})),
                "other": team("other", &root.join(".team/other"),
                    json!({"owner_team_id": "other", "status": "stopped", "provider": "claude", "session_id": SID})),
                "leader-0123456789abcdef": {"team_key": "leader-0123456789abcdef", "agents": {}, "status": "alive"}
            }
        });
        std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        Self(root)
    }
    fn roster(&self) -> String {
        self.0.join(".team/current").canonicalize().unwrap().to_string_lossy().into_owned()
    }
    fn run(&self, args: &[&str]) -> std::process::Output {
        // Hermetic: nothing is inherited but the toolchain basics; HOME and cwd are the workspace.
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear();
        for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.env("HOME", &self.0).current_dir(&self.0)
            .args(args).arg("--workspace").arg(&self.0).output().unwrap()
    }
    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{args:?} JSON: {error}: {}", String::from_utf8_lossy(&output.stdout)))
    }
}

#[test]
fn r_status_names_the_team_and_its_captured_sibling() {
    let ws = Workspace::new("status");
    let status = ws.json(&["status", "--team", "research", "--json"]);
    assert_eq!(status["team_key"], json!("research"), "status --json names the selected team key: {status}");
    assert_eq!(status["shares_roster_with"], json!(["current"]), "the symlinked spelling is the same roster folder: {status}");
    let warning = &status["sibling_warning"];
    assert_eq!(
        warning["teams"],
        json!([{"team": "current", "roster": ws.roster(), "owner": "none", "seats": [{"agent": "alpha", "session_id": SID}]}]),
        "sibling_warning names the sibling with captured seats, by physical roster path: {status}"
    );
    assert_eq!(
        warning["message"],
        json!(format!(
            "this workspace also has team current with captured seats alpha on the same roster folder {}; this answer is about team research",
            ws.roster()
        )),
        "the warning message names the sibling, its seats, the folder and this team: {status}"
    );
    assert_eq!(status["nodes"][0].as_object().map(|node| node.len()), Some(9), "nodes stay nine fields: {status}");
}

#[test]
fn r_sibling_without_captured_seats_is_listed_but_not_warned() {
    let ws = Workspace::new("uncaptured");
    let status = ws.json(&["status", "--team", "current", "--json"]);
    assert_eq!(status["shares_roster_with"], json!(["research"]), "{status}");
    assert!(status.get("sibling_warning").is_some_and(Value::is_null), "research holds no captured seat, so the warning is null: {status}");
}

#[test]
fn r_unshared_team_has_an_empty_list_and_a_null_warning() {
    let ws = Workspace::new("unshared");
    let status = ws.json(&["status", "--team", "other", "--json"]);
    assert_eq!(
        (status.get("team_key").cloned(), status.get("shares_roster_with").cloned(), status.get("sibling_warning").cloned()),
        (Some(json!("other")), Some(json!([])), Some(Value::Null)),
        "the keys are always present; a leader-only registration is never a sibling: {status}"
    );
}

#[test]
fn r_human_status_shows_the_shared_roster_and_the_warning() {
    let ws = Workspace::new("human");
    let output = ws.run(&["status", "--team", "research"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("shares roster with: current (this team: research)"), "human status: {text}");
    assert!(
        text.lines().any(|line| line.starts_with("warning: this workspace also has team current")),
        "human status carries the warning line: {text}"
    );
}

#[test]
fn r_locate_lists_each_shared_roster_folder() {
    let ws = Workspace::new("locate");
    let all = ws.json(&["locate", "--json"]);
    assert_eq!(
        all["shared_rosters"],
        json!([{"roster": ws.roster(), "teams": ["current", "research"]}]),
        "locate lists only folders recorded by two or more teams: {all}"
    );
    let scoped = ws.json(&["locate", "--team", "other", "--json"]);
    assert_eq!(scoped["shared_rosters"], json!([]), "a team on its own folder shares nothing: {scoped}");
}

#[test]
fn g_status_keeps_nodes_without_polling_advisory() {
    let ws = Workspace::new("nodes");
    let status = ws.json(&["status", "--team", "research", "--json"]);
    assert_eq!(status["nodes"][0]["name"], json!("alpha"), "{status}");
    assert!(status.get("polling_advisory").is_none(), "{status}");
}
