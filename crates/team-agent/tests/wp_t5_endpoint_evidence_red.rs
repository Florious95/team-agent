//! A failed old-server client query is not proof that the server disappeared.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "fixtures/wp_t5/case.rs"]
mod fixture;
use fixture::{Case, TEAM};

#[test]
fn old_list_sessions_permission_error_keeps_worker_binding() {
    let mut case = Case::new();
    case.live_old();
    case.seed(&case.candidate);
    let receipt = case.claim(Some(&case.old));
    assert!(
        !case.probe_argv(&case.old, "denied").is_empty(),
        "old list-sessions denial was not injected"
    );
    case.check_candidate_forwarded();
    let state = case.state();
    case.check_kept(&state);
    case.check_kept(&state["teams"][TEAM]);
    assert_eq!(receipt["persisted"], false);
}
