//! Delivery history of a legacy seat at the post-delivery observation boundary: once a business
//! message has been physically delivered to it, its row records `first_send_at`. Contract seats
//! record the same history on the send path itself; see `tests/contract_seat_delivery_history_red.rs`.
//!
//! `g_*` cases are guards that stay green.
#![cfg(unix)]
use serde_json::{json, Value};

const TEAM: &str = "keep";
const SEAT: &str = "worker";

/// Delivers one business message to `row` through the post-delivery observation boundary and
/// returns the observation outcome with the row as persisted afterwards.
fn deliver_to(row: Value) -> (Result<(), String>, Value) {
    let ws = super::TestWorkspace::new();
    let team = json!({
        "team_key": TEAM, "active_team_key": TEAM, "workspace": ws.path(), "status": "alive",
        "session_name": format!("team-cdh-{TEAM}"), "agents": { SEAT: row },
    });
    let mut file = team.clone();
    file["teams"] = json!({ TEAM: team });
    let path = crate::state::persist::runtime_state_path(ws.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();

    let outcome =
        crate::provider::session::capture::observe_physical_delivery(ws.path(), Some(TEAM), &team, "", SEAT);
    let after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    (outcome, after["teams"][TEAM]["agents"][SEAT].clone())
}

#[test]
fn g_a_business_message_delivered_to_a_legacy_seat_records_its_first_send() {
    let (outcome, row) = deliver_to(json!({
        "provider": "codex", "status": "running", "pane_id": "%1", "owner_team_id": TEAM, "team_key": TEAM,
        "session_id": "11111111-2222-3333-4444-555555555555",
    }));
    assert!(
        row["first_send_at"].as_str().is_some_and(|stamp| !stamp.is_empty()),
        "delivery history contract: a legacy seat's row records `first_send_at` after a delivered business message; \
         outcome={outcome:?} row={row}"
    );
}
