#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "fixtures/wp_t4/interleave.rs"]
mod interleave;
#[path = "fixtures/wp_t4/rig.rs"]
mod rig;
use rig::{success, Gate, Rig};
use serde_json::Value;

#[test]
fn legacy_primary_commit_survives_claim() {
    interleave::check(
        "legacy",
        "legacy sibling team B reverted to pre-claim snapshot",
        |race| {
            use serde_json::json;
            use team_agent::state::projection;
            let initial = race.state();
            assert!(initial["teams"].get("b").is_none());
            assert_eq!(initial["team_key"], "b");
            let mut b = projection::compact_team_state(&initial);
            b["team_depth"] = json!(2);
            projection::save_team_scoped_state(&race.ws, &b).unwrap();
            assert_eq!(race.state()["team_depth"], 2);
        },
    );
}

#[test]
fn single_team_claim_bytes() {
    let r = Rig::new();
    r.seed("single");
    let o = r.claim("%0", true);
    let v = success(&o);
    assert_eq!(v["reason"], "vacant_acquired");
    assert_eq!(r.state()["teams"]["a"]["leader_receiver"]["pane_id"], "%0");
    assert_eq!(r.state()["teams"]["a"]["team_owner"]["pane_id"], "%0");
    assert_eq!(r.witness(&o), include_str!("fixtures/wp_t4/single.golden"));
}

#[test]
fn untouched_migration_sensitive_sibling() {
    let r = Rig::new();
    r.seed("migration");
    let before = r.state()["teams"]["b"].clone();
    let o = r.claim("%0", true);
    success(&o);
    assert_eq!(
        r.state()["teams"]["b"],
        before,
        "the claim must not backfill an unrelated receiver"
    );
    assert_eq!(
        r.state().pointer("/teams/a/team_owner/pane_id").unwrap(),
        "%0"
    );
    assert_eq!(r.witness(&o), include_str!("fixtures/wp_t4/two.golden"));
}

#[test]
fn concurrent_claims_from_same_old_binding_have_one_winner() {
    let r = Rig::new();
    r.seed("single");
    success(&r.claim("%0", true));
    let old = r.state()["teams"]["a"]["team_owner"]["owner_epoch"]
        .as_u64()
        .unwrap();
    let p = r.open_pane(false, "two");
    let q = r.open_pane(false, "three");
    let mut first = Gate::start(&r, &p, "nonce");
    let mut second = Gate::start(&r, &q, "nonce");
    first.reached();
    second.reached();
    success(&first.finish());
    let loss = second.finish();
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&loss.stdout),
        String::from_utf8_lossy(&loss.stderr)
    );
    assert!(
        !loss.status.success()
            && diagnostic.contains("fresh caller owner/receiver changed before commit"),
        "wrong second outcome: {diagnostic}"
    );
    let a = &r.state()["teams"]["a"];
    for k in ["team_owner", "leader_receiver"] {
        assert_eq!(a[k]["pane_id"], *p);
        assert_eq!(a[k]["owner_epoch"], old + 1);
    }
}

fn worker_fixture(r: &Rig) -> (String, impl Drop) {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{fs, path::PathBuf};

    r.seed("canonical");
    success(&r.claim("%0", true));
    let worker = r.tmux(&[
        "new-session",
        "-d",
        "-s",
        "workers",
        "-n",
        "worker",
        "-P",
        "-F",
        "#{pane_id} #{pane_pid}",
        "-c",
        r.ws.to_str().unwrap(),
        "sleep",
        "27",
    ]);
    let (pane, pid) = worker.split_once(' ').unwrap();
    let pid: u32 = pid.parse().unwrap();
    let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
    for (field, value) in [
        ("workspace", r.ws.to_str().unwrap()),
        ("team", "a"),
        ("generation", "g1"),
    ] {
        let option = format!("@team_agent_owner_{field}");
        r.tmux(&["set-option", "-t", "=workers:", &option, value]);
    }
    let mut state = r.state();
    for view in ["", "/teams/a"] {
        let row = state.pointer_mut(view).unwrap();
        row["session_name"] = json!("workers");
        row["generation"] = json!("g1");
        row["tmux_socket"] = row["leader_receiver"]["tmux_socket"].clone();
        row["agents"] = json!({"worker": {
            "agent_id":"worker", "provider":"fake", "window":"worker", "status":"running",
            "owner_team_id":"a", "pane_id":pane, "pane_pid":pid, "pane_birth_identity":birth
        }});
    }
    fs::write(r.state_path(), serde_json::to_vec(&state).unwrap()).unwrap();

    // The CLI creates one ephemeral submit lock outside the workspace. Remove only our exact key.
    struct SubmitLock(PathBuf);
    impl Drop for SubmitLock {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let submits = r.ws.join(".team/submit-followups/a");
    let key = Sha256::digest(submits.to_string_lossy().as_bytes());
    let lock = r.root.join("agenda").join(format!("team-agent.agenda.{key:x}.lock"));
    assert!(!lock.try_exists().unwrap());
    (pane.to_owned(), SubmitLock(lock))
}

#[test]
fn scoped_worker_stop_control() {
    let r = Rig::new();
    let (_pane, _owned) = worker_fixture(&r);
    let output = r.team_cmd("%0", "stop").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(r.state()["teams"]["a"]["status"], "shutdown");
}

#[test]
fn scoped_stop_does_not_count_concurrent_read_only_cli_as_worker_residue() {
    let r = Rig::new();
    let (pane, _owned) = worker_fixture(&r);
    let mut readers = ["status", "locate"].map(|verb| Gate::reader(&r, verb));
    for reader in &mut readers {
        reader.reached();
    }
    let output = r.team_cmd("%0", "stop").output().unwrap();
    for reader in readers {
        let result = reader.finish();
        assert!(result.status.success(), "{result:?}");
    }
    let remaining = r.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
    assert!(!remaining.lines().any(|id| id == pane));
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let step = &receipt["steps"][0]["receipt"];
    assert_eq!(
        step["residuals"]["processes"],
        serde_json::json!([]),
        "read-only CLI observers are not surviving workers: {receipt}"
    );
    assert!(output.status.success(), "{receipt}");
    assert_eq!(r.state()["teams"]["a"]["status"], "shutdown");
}

#[test]
fn stop_preserves_confirmed_worker_effects_when_a_claim_updates_the_receiver() {
    use serde_json::json;

    let r = Rig::new();
    let (pane, _owned) = worker_fixture(&r);
    let next = r.open_pane(false, "next");
    // Hold the real close after the stop snapshot; publish a fresh receiver before writeback.
    let mut stop = Gate::stop(&r, "%0");
    stop.reached();
    success(&r.claim(&next, true));
    let output = stop.finish();
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    let saved = &r.state()["teams"]["a"];
    assert_eq!(saved["leader_receiver"]["pane_id"], next);
    assert_eq!(saved["agents"]["worker"]["status"], "stopped");
    let remaining = r.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
    assert!(!remaining.lines().any(|id| id == pane));
    assert!(!output.status.success(), "the receiver changed: {receipt}");
    assert_eq!(
        receipt["status"], "partial",
        "a confirmed worker close is not a no-effect failure: {receipt}"
    );
    assert_eq!(
        receipt["effects"][0]["effects"]["worker_seats_stopped"],
        json!(["worker"])
    );
    assert!(!receipt["last_confirmed_effect"].is_null());
}

#[test]
fn non_active_claim_retains_legacy_primary() {
    let r = Rig::new();
    r.seed("legacy");
    let o = r.claim("%0", true);
    let v = success(&o);
    assert_eq!(v["requested_team"], "a");
    assert_eq!(v["resolved_team"], "a");
    assert_eq!(v["topology_convergence"]["status"] != "converged", true);
    let s = r.state();
    assert_eq!(s["team_key"], "b");
    assert_eq!(s["session_name"], "other");
    assert_eq!(s["active_team_key"], "b");
    assert_eq!(s["teams"]["a"]["team_owner"]["pane_id"], "%0");
    assert_eq!(s["team_depth"], 1);
    assert_eq!(s["teams"]["b"]["team_depth"], 1);
    assert_eq!(s["extension"], s["teams"]["b"]["extension"]);
}

#[test]
fn different_live_owner_requires_confirmation() {
    let r = Rig::new();
    r.seed("single");
    success(&r.claim("%0", true));
    let pre = r.state();
    let pane = r.open_pane(false, "two");
    let o = r.claim(&pane, false);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["status"], "refused");
    assert_eq!(v["reason"], "force_confirm_required");
    assert_eq!(
        v["action"],
        "rerun with --confirm to take over the live leader pane"
    );
    assert_eq!(
        r.state()["teams"]["a"]["team_owner"],
        pre["teams"]["a"]["team_owner"]
    );
    assert_eq!(
        r.state()["teams"]["a"]["leader_receiver"],
        pre["teams"]["a"]["leader_receiver"]
    );
    success(&r.claim(&pane, true));
    assert_eq!(
        r.state()["teams"]["a"]["team_owner"]["owner_epoch"]
            .as_u64()
            .unwrap(),
        pre["teams"]["a"]["team_owner"]["owner_epoch"]
            .as_u64()
            .unwrap()
            + 1
    );
    for k in ["team_owner", "leader_receiver"] {
        assert_eq!(r.state()["teams"]["a"][k]["pane_id"], *pane);
    }
}
