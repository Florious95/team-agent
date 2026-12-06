//! U1 wave-2 contracts: what remains is the U1-A projection regression guard.
//!
//! Wave-2 also covered U1-B (a `list_targets` error is server jitter, not an
//! empty pane list) and U1-C (the legacy delivery engine's pre-inject peek read
//! the whole scrollback instead of a tail). Those cases were excised together
//! with the retired delivery engine (`35400d7cd`, `c6991f537`); the peek site
//! they pinned no longer exists, so this header no longer cites its lines. The
//! Codex trust-prompt recognizer lives in `provider/startup_prompt.rs`
//! (`has_actionable_trust_shape`) and is guarded by its own tests.

use super::*;
use crate::transport::test_support::OfflineTransport;
use crate::transport::{PaneId, PaneLiveness, SessionName, WindowName};

fn pane_info_w(pane_id: &str, session: &str, window: &str) -> PaneInfo {
    PaneInfo {
        pane_id: PaneId::new(pane_id),
        session: SessionName::new(session),
        window_index: None,
        window_name: Some(WindowName::new(window)),
        pane_index: None,
        tty: None,
        current_command: None,
        current_path: None,
        active: true,
        pane_pid: None,
        leader_env: BTreeMap::new(),
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// U1-A — LEADER pane_id drift fallback chain
// ═════════════════════════════════════════════════════════════════════════════


/// **Regression guard**: when NEITHER the team entry NOR the root state has
/// `session_name`, projection must still produce a `session_name` key with
/// JSON null (Python `setdefault(null)` contract — keeps the existing
/// `project_top_level_view_does_not_fall_to_toplevel_owner_when_teams_exist`
/// behaviour intact; see that test in `state/projection.rs`).
#[test]
fn u1_a_project_top_level_view_inserts_null_session_name_when_neither_root_nor_entry_has_it() {
    let state = serde_json::json!({
        // NO root session_name.
        "teams": {
            "t1": {
                "agents": {},
                // NO entry session_name.
            }
        }
    });
    let projected = crate::state::projection::project_top_level_view(&state, "t1");
    assert!(
        projected.get("session_name").is_some(),
        "regression guard: projection must always insert session_name key \
         (Python setdefault contract); got {projected:?}"
    );
    assert_eq!(
        projected.get("session_name"),
        Some(&serde_json::Value::Null),
        "regression guard: when neither root nor entry has session_name, the \
         projected value is JSON null (unchanged from main HEAD behaviour); \
         got {:?}",
        projected.get("session_name")
    );
}
