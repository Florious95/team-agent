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
