//! A claim that writes a new binding records the claimer's own leader identity in `team_owner` and
//! `leader_receiver`: `TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE`, else the caller's
//! `TEAM_AGENT_LEADER_SESSION_UUID`, else derived, the precedence the owner gate reads. A claim
//! from another pane never keeps the predecessor's uuid, so a same-roster start by the displaced
//! leader names the team's new owner `another_live_leader`. The bound pane re-claiming keeps the
//! owner's own uuid and epoch.
//!
//! Real tmux on a private socket; every pane runs `sleep` and the server is killed on drop.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};

const SID: &str = "11111111-2222-4333-8444-555555555555";
const UA: &str = "aaaaaaaa00004000800000000000000a";
const UB: &str = "bbbbbbbb00004000800000000000000b";
const UX: &str = "cccccccc00004000800000000000000c";
const UO: &str = "dddddddd00004000800000000000000d";

struct Rig {
    root: PathBuf,
    ws: PathBuf,
    socket: PathBuf,
}

impl Rig {
    /// Workspace `w` holds team `a` (roster `.team/current`, seat alpha with a captured session)
    /// and no binding yet; panes A and B are two live windows of one private tmux server.
    fn new(tag: &str) -> (Self, String, String) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let raw = std::env::temp_dir().join(format!("cu-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&raw).unwrap();
        let root = raw.canonicalize().unwrap();
        for dir in ["w/.team/runtime", "w/.team/current/agents", "home", "tm", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let ws = root.join("w");
        std::fs::write(ws.join(".team/current/TEAM.md"), "---\nname: current\n---\nTeam.\n").unwrap();
        std::fs::write(
            ws.join(".team/current/agents/alpha.md"),
            "---\nname: alpha\nrole: alpha\nprovider: claude\nmodel: claude-haiku-5-5\n---\nWork.\n",
        )
        .unwrap();
        let team = json!({"team_key": "a", "active_team_key": "a", "session_name": "lead", "team_depth": 0,
            "team_dir": ws.join(".team/current"), "tasks": [],
            "agents": {"alpha": {"owner_team_id": "a", "status": "stopped", "provider": "claude", "session_id": SID}}});
        let mut state = team.clone();
        state["teams"] = json!({"a": team});
        std::fs::write(ws.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        let socket = root.join("s");
        assert!(socket.as_os_str().len() < 103, "runner TMPDIR too long for a tmux socket");
        let rig = Self { root, ws, socket };
        let a = rig.open_pane(true, "a");
        let b = rig.open_pane(false, "b");
        (rig, a, b)
    }

    fn tmux(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.root.join("home"))
            .env("TMUX_TMPDIR", self.root.join("tm"))
            .current_dir(&self.ws)
            .args(["-f", "/dev/null", "-S"])
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim_end().to_owned()
    }

    fn open_pane(&self, first: bool, name: &str) -> String {
        let target: &[&str] = if first { &["new-session", "-s", "lead"] } else { &["new-window", "-t", "lead:"] };
        let ws = self.ws.to_str().unwrap();
        let tail = ["-d", "-n", name, "-P", "-F", "#{pane_id}", "-c", ws, "sleep", "60"];
        self.tmux(&[target, &tail[..]].concat())
    }

    /// The shipped binary run from leader `pane`'s shell, with that leader's uuid variables.
    fn as_leader(&self, pane: &str, uuid: &[(&str, &str)], args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.env_clear();
        for key in ["PATH", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tm"))
            .env("USER", "fixture")
            .env("TMUX", format!("{},1,0", self.socket.display()))
            .env("TMUX_PANE", pane)
            .env("TEAM_AGENT_WORKSPACE", &self.ws)
            .envs(uuid.iter().copied())
            .current_dir(&self.ws)
            .args(args)
            .arg("--workspace")
            .arg(&self.ws)
            .output()
            .unwrap()
    }

    fn claim(&self, pane: &str, uuid: &[(&str, &str)], confirm: bool) -> Value {
        let mut args = vec!["claim-leader", "--team", "a", "--json"];
        if confirm {
            args.push("--confirm");
        }
        let output = self.as_leader(pane, uuid, &args);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        assert!(
            output.status.success() && receipt["ok"] == json!(true),
            "claim from {pane} succeeds: exit {:?} {receipt} {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        receipt
    }

    fn binding(&self) -> (Value, Value) {
        let state: Value =
            serde_json::from_slice(&std::fs::read(self.ws.join(".team/runtime/state.json")).unwrap()).unwrap();
        let team = &state["teams"]["a"];
        let pick = |record: &Value| json!({"pane_id": record["pane_id"], "leader_session_uuid": record["leader_session_uuid"]});
        (pick(&team["team_owner"]), pick(&team["leader_receiver"]))
    }

    fn owner_epoch(&self) -> Value {
        let state: Value =
            serde_json::from_slice(&std::fs::read(self.ws.join(".team/runtime/state.json")).unwrap()).unwrap();
        state["teams"]["a"]["team_owner"]["owner_epoch"].clone()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = Command::new("tmux").env_clear().env("PATH", std::env::var_os("PATH").unwrap())
            .args(["-f", "/dev/null", "-S"]).arg(&self.socket).arg("kill-server").output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn r_a_claim_from_another_live_pane_records_the_claimers_own_uuid_and_the_predecessor_reads_another_live_leader() {
    let (rig, a, b) = Rig::new("takeover");
    // Leader A holds team a under its own uuid UA.
    rig.claim(&a, &[("TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE", UA), ("TEAM_AGENT_LEADER_SESSION_UUID", UA)], false);
    assert_eq!(rig.binding().0, json!({"pane_id": a, "leader_session_uuid": UA}), "A owns team a");
    // Leader B, alive in its own pane with its own uuid UB, takes the team over.
    rig.claim(&b, &[("TEAM_AGENT_LEADER_SESSION_UUID", UB)], true);
    let expected = json!({"pane_id": b, "leader_session_uuid": UB});
    assert_eq!(
        rig.binding(),
        (expected.clone(), expected),
        "team_owner and leader_receiver record the claimer B by its pane and its own uuid, never A's"
    );
    // A, now displaced, creates a team from the same roster: team a belongs to live leader B.
    let output = rig.as_leader(
        &a,
        &[("TEAM_AGENT_LEADER_SESSION_UUID", UA)],
        &["start", "--from", ".team/current", "--team", "beta", "--dry-run", "--json"],
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    assert_eq!(
        (receipt["reason"].clone(), receipt["siblings"][0]["team"].clone(), receipt["siblings"][0]["owner"].clone()),
        (json!("roster_shared_with_captured_sibling"), json!("a"), json!("another_live_leader")),
        "A is not the owner of the team B took over: {receipt} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actions = receipt["next_actions"].as_array().cloned().unwrap_or_default();
    assert!(
        actions.len() == 1 && actions[0].as_str().is_some_and(|step| step.contains("--fresh-roster")),
        "only the --fresh-roster start is offered: {actions:?}"
    );
}

#[test]
fn r_a_vacant_claim_records_the_callers_own_uuid() {
    let (rig, _a, b) = Rig::new("vacant");
    let receipt = rig.claim(&b, &[("TEAM_AGENT_LEADER_SESSION_UUID", UB)], false);
    assert_eq!(receipt["reason"], json!("vacant_acquired"), "{receipt}");
    let expected = json!({"pane_id": b, "leader_session_uuid": UB});
    assert_eq!(rig.binding(), (expected.clone(), expected), "the new binding carries the caller's own uuid");
}

#[test]
fn g_the_bound_pane_reclaiming_keeps_the_owners_uuid_and_epoch() {
    let (rig, a, _b) = Rig::new("renew");
    rig.claim(&a, &[("TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE", UA)], false);
    let before = (rig.binding(), rig.owner_epoch());
    let receipt = rig.claim(&a, &[("TEAM_AGENT_LEADER_SESSION_UUID", UX)], false);
    assert_eq!(
        (receipt["status"].clone(), receipt["reason"].clone()),
        (json!("claimed"), Value::Null),
        "the bound receiver re-claiming is an in-place refresh: {receipt}"
    );
    assert_eq!((rig.binding(), rig.owner_epoch()), before, "a refresh keeps the owner's own uuid and epoch");
}

#[test]
fn g_an_override_uuid_still_wins_over_the_callers_uuid() {
    let (rig, a, _b) = Rig::new("override");
    rig.claim(&a, &[("TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE", UO), ("TEAM_AGENT_LEADER_SESSION_UUID", UB)], false);
    let expected = json!({"pane_id": a, "leader_session_uuid": UO});
    assert_eq!(rig.binding(), (expected.clone(), expected), "the override comes first, as in the owner gate");
}
