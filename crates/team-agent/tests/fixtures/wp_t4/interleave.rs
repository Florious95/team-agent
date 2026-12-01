use super::rig::{success, Gate, Rig};
use serde_json::Value;
use team_agent::state::projection;

/// Control determines where a *successful claim* leaves B: not a pre-claim snapshot.
pub fn check(shape: &str, signature: &str, commit: impl FnOnce(&Rig)) {
    let legacy = shape == "legacy";
    let control = Rig::new();
    control.seed(shape);
    let c = control.claim("%0", true);
    let receipt = success(&c);
    assert_eq!(receipt["reason"], "vacant_acquired");
    assert_eq!(receipt["requested_team"], "a");
    assert_eq!(receipt["resolved_team"], "a");
    assert_ne!(receipt["topology_convergence"]["status"], "converged");
    let s0 = control.state();
    assert_eq!(s0["team_key"], if legacy { "b" } else { "a" });
    assert_eq!(s0["active_team_key"], s0["team_key"]);
    assert_eq!(s0["teams"]["a"]["team_owner"]["pane_id"], "%0");
    assert_eq!(s0["teams"]["a"]["leader_receiver"]["owner_epoch"], 1);
    let b_depth = |s: &Value| projection::project_top_level_view(s, "b")["team_depth"].clone();
    assert_eq!(b_depth(&s0), 1);
    assert_eq!(s0["teams"]["b"]["extension"]["only_b"], "retain");
    if legacy {
        assert_eq!(s0["team_depth"], 1);
        assert_eq!(s0["session_name"], "other");
    }
    let text = control.witness(&c);
    let (head, body) = text.split_once("[state]\n").unwrap();
    let (before, events) = body.split_once("\n[events]").unwrap();
    let old = "\"team_depth\": 1";
    assert_eq!(
        before.matches(old).count(),
        if legacy { 2 } else { 1 },
        "the control has the B depth only at the asserted B locations"
    );
    let expected = format!(
        "{head}[state]\n{}\n[events]{events}",
        before.replace(old, "\"team_depth\": 2")
    );

    let race = Rig::new();
    race.seed(shape);
    let mut g = Gate::start(&race, "%0", "list");
    g.reached();
    commit(&race);
    let committed = race.state();
    assert_eq!(committed["teams"]["b"]["team_key"], "b");
    assert_eq!(b_depth(&committed), 2);
    let o = g.finish();
    success(&o);
    let s1 = race.state();
    assert_eq!(s1["teams"]["a"]["team_owner"]["pane_id"], "%0");
    assert_eq!(b_depth(&s1), 2, "{signature}");
    if legacy {
        assert_eq!(s1["team_depth"], 2, "{signature}");
    }
    assert_eq!(
        race.witness(&o),
        expected,
        "only B's committed depth may change"
    );
}
