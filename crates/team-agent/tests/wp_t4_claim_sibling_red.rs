#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "fixtures/wp_t4/interleave.rs"]
mod interleave;
#[path = "fixtures/wp_t4/rig.rs"]
mod rig;

#[test]
fn canonical_sibling_commit_survives_claim() {
    interleave::check(
        "canonical",
        "sibling team B row reverted to pre-claim snapshot",
        |race| {
            use serde_json::json;
            use team_agent::state::repository::{StateRepository, StateWriteIntent};
            let view = StateRepository::new(&race.ws)
                .commit(StateWriteIntent::AnnotateTeamDepth { team_key: "b" }, |b| {
                    b["team_depth"] = json!(2)
                })
                .unwrap();
            assert_eq!(view["team_depth"], 2);
        },
    );
}
