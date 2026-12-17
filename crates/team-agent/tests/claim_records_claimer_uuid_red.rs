//! A new claim records the actual caller's UUID on both binding records.
//! A displaced leader must see a captured sibling owned by another live leader.
//! The same pane refreshing an existing lease keeps its own UUID and epoch.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "e2e/framework.rs"]
pub mod framework;

use framework::hermetic_guard::{fixture_tmux_binary, HermeticTestEnv};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

const SID: &str = "11111111-2222-4333-8444-555555555555";
struct Rig {
    caller: HermeticTestEnv,
    ws: PathBuf,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let caller = HermeticTestEnv::for_subprocess_with_leader(tag);
        let ws = caller.workspace("claim");
        for dir in [".team/runtime", ".team/current/agents"] {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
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
        Self { caller, ws }
    }

    fn tmux(&self, args: &[&str]) -> String {
        let mut command = Command::new(fixture_tmux_binary());
        self.caller.configure_command(&mut command);
        let output = command.args(args).output().unwrap();
        assert!(output.status.success(), "tmux {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn pane(&self) -> String {
        self.tmux(&["display-message", "-p", "#{pane_id}"])
    }

    fn derived_uuid(&self) -> String {
        team_agent::leader::leader_identity_context(&self.ws, Some("a"), None)
            .unwrap()
            .leader_session_uuid
            .to_string()
    }

    fn assert_binding(&self, pane: &str, receipt: &Value) {
        let uuid = receipt["team_owner"]["leader_session_uuid"]
            .as_str()
            .unwrap();
        assert!(
            uuid.len() == 32 && uuid.bytes().all(|b| b.is_ascii_hexdigit()),
            "{receipt}"
        );
        for key in ["team_owner", "leader_receiver"] {
            assert_eq!(receipt[key]["pane_id"], pane, "{receipt}");
            assert_eq!(receipt[key]["leader_session_uuid"], uuid, "{receipt}");
        }
        let expected = json!({"pane_id": pane, "leader_session_uuid": uuid});
        assert_eq!(
            self.binding(),
            (expected.clone(), expected),
            "both persisted records must match the live claimer's receipt"
        );
    }

    fn claim(&self) -> Value {
        let output = self.caller.run_cli(
            &self.ws,
            &[
                "claim-leader",
                "--workspace",
                ".",
                "--team",
                "a",
                "--detail",
                "--json",
            ],
        );
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            output.status.success() && receipt["ok"] == true,
            "claim failed: {output:?}"
        );
        self.assert_binding(&self.pane(), &receipt);
        receipt
    }

    // A second, genuinely independent process on the same server must still be
    // alive when the first leader inspects the roster after its displacement.
    fn takeover(&self) -> (String, Value) {
        let pane = self.tmux(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-c",
            self.ws.to_str().unwrap(),
            "/bin/sh",
            "-c",
            r#""$1" claim-leader --workspace . --team a --confirm --detail --json > out 2> err
               echo $? > status.tmp; mv status.tmp status; exec sleep 60"#,
            "claim",
            env!("CARGO_BIN_EXE_team-agent"),
        ]);
        let status = self.ws.join("status");
        framework::wait_for_or_panic("takeover", || status.exists(), Duration::from_secs(30));
        let out = std::fs::read_to_string(self.ws.join("out")).unwrap();
        let err = std::fs::read_to_string(self.ws.join("err")).unwrap();
        assert_eq!(
            std::fs::read_to_string(status).unwrap().trim(),
            "0",
            "{out} {err}"
        );
        let receipt: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(receipt["ok"], true, "{receipt}");
        assert_eq!(receipt["reason"], "confirmed_takeover", "{receipt}");
        self.assert_binding(&pane, &receipt);
        (pane, receipt)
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

#[test]
fn r_a_claim_from_another_live_pane_records_the_claimers_own_uuid_and_the_predecessor_reads_another_live_leader() {
    let rig = Rig::new("takeover");
    let a = rig.pane();
    let first = rig.claim();
    let (b, takeover) = rig.takeover();
    assert_ne!(a, b);
    // A, now displaced, creates a team from the same roster: team a belongs to live leader B.
    let output = rig.caller.run_cli(
        &rig.ws,
        &[
            "start",
            "--workspace",
            ".",
            "--from",
            ".team/current",
            "--team",
            "beta",
            "--dry-run",
            "--json",
        ],
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    assert_ne!(
        first["team_owner"]["leader_session_uuid"], takeover["team_owner"]["leader_session_uuid"],
        "the new leader must never inherit its predecessor's UUID; displaced caller saw {receipt}"
    );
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
    let rig = Rig::new("vacant");
    let receipt = rig.claim();
    assert_eq!(receipt["reason"], json!("vacant_acquired"), "{receipt}");
}

#[test]
fn g_the_bound_pane_reclaiming_keeps_the_owners_uuid_and_epoch() {
    let rig = Rig::new("renew");
    rig.claim();
    let before = (rig.binding(), rig.owner_epoch());
    let receipt = rig.claim();
    assert_eq!(
        (receipt["status"].clone(), receipt["reason"].clone()),
        (json!("claimed"), Value::Null),
        "the bound receiver re-claiming is an in-place refresh: {receipt}"
    );
    assert_eq!((rig.binding(), rig.owner_epoch()), before, "a refresh keeps the owner's own uuid and epoch");
}

#[test]
fn g_the_bound_owners_recorded_uuid_takes_precedence_over_a_new_derivation() {
    let rig = Rig::new("recorded");
    let first = rig.claim();
    // A previous launch assigned an identity different from a fresh derivation.
    let assigned = "dddddddd00004000800000000000000d";
    let fallback = rig.derived_uuid();
    assert_ne!(assigned, fallback);
    assert_ne!(first["team_owner"]["leader_session_uuid"], assigned);
    let path = rig.ws.join(".team/runtime/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for key in ["team_owner", "leader_receiver"] {
        state[key]["leader_session_uuid"] = json!(assigned);
        state["teams"]["a"][key]["leader_session_uuid"] = json!(assigned);
    }
    std::fs::write(path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    let expected = json!({"pane_id": rig.pane(), "leader_session_uuid": assigned});
    assert_eq!(rig.binding(), (expected.clone(), expected.clone()));
    rig.claim();
    assert_eq!(
        rig.binding(),
        (expected.clone(), expected),
        "refresh must retain the recorded owner identity"
    );
    assert_ne!(
        first["team_owner"]["leader_session_uuid"], fallback,
        "A's observed pane lifetime must differ from the unbound identity"
    );
}
