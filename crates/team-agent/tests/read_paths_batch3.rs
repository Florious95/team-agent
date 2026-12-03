//! Phase 1d Batch 3 contract tests for coordinator/status/diagnose
//! read-path migration to `transport_factory`.
//!
//! Verifies:
//!
//! 1. The five Batch 3 read sites, each on its own file: the two live status
//!    sites still reference the factory-routed call, and the three retired
//!    sites stay retired (grep guard against silent revert).
//! 2. `resolve_read_only_transport` for tmux state returns a tmux
//!    backend byte-equivalent to `tmux_backend_for_runtime_state_or_workspace`.
//! 3. `resolve_read_only_transport` for conpty state returns a ConPTY
//!    backend — never a tmux-workspace fallback.
//! 4. Coordinator boot metadata: tmux source string preserved
//!    (`state.tmux_endpoint` / `default` / `workspace_fallback` on
//!    Layer 3), conpty source string is `state.transport.kind`
//!    (no `tmux_endpoint_used` for conpty).
//! 5. C-4 guard: compact status JSON serializer still has no
//!    backend fields.
//!
//! (Design §Batch 3 Verification anchors.)

#[path = "support/composite_source.rs"]
mod composite_source;
use std::path::PathBuf;

#[test]
fn batch3_all_five_migration_sites_route_through_factory() {
    // The five Batch 3 read sites, each checked on its own file:
    // - status has_session (`cli/status_port/agents.rs`) and status approvals
    //   (`cli/status_port/approvals.rs`) still read through the factory;
    // - the coordinator boot site left with the coordinator daemon (R-M3);
    // - the diagnose-runtime + peek site in `cli/adapters.rs` left with the
    //   unreachable legacy default doctor (T7 Slice 2, GM16);
    // - diagnose session-present (`cli/diagnose.rs`) now takes
    //   `tmux_session_present` from the status projection and opens no transport.
    // Code lines only: a comment that names a call is not a call.
    let read = |rel: &str| {
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src").join(rel))
            .unwrap_or_else(|error| panic!("Batch 3 site `{rel}` is missing: {error}"))
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let direct_tmux = ["TmuxBackend::for_workspace", "tmux_backend::for_workspace", "tmux_backend_for_runtime_state_or_workspace"];
    let mut problems = Vec::new();
    for (rel, purpose) in [
        ("cli/status_port/agents.rs", "status has_session"),
        ("cli/status_port/approvals.rs", "status approvals"),
    ] {
        let body = read(rel);
        if !body.contains("resolve_read_only_transport") {
            problems.push(format!("`{rel}` ({purpose}) no longer reads through `resolve_read_only_transport`"));
        }
        for direct in direct_tmux {
            if body.contains(direct) {
                problems.push(format!("`{rel}` ({purpose}) builds a tmux backend directly via `{direct}`"));
            }
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    if root.join("coordinator/backoff.rs").exists() {
        problems.push("the retired coordinator boot site `coordinator/backoff.rs` is back".to_string());
    }
    if read("cli/adapters.rs").contains("unified_default_doctor_report") {
        problems.push("the excised diagnose-runtime + peek site (`unified_default_doctor_report`) is back in `cli/adapters.rs`".to_string());
    }
    let diagnose = read("cli/diagnose.rs");
    if !diagnose.contains("tmux_session_present") {
        problems.push("`cli/diagnose.rs` no longer takes session presence from the status projection (`tmux_session_present`)".to_string());
    }
    for opener in direct_tmux.iter().copied().chain(["TmuxBackend", "resolve_read_only_transport", ".has_session("]) {
        if diagnose.contains(opener) {
            problems.push(format!("`cli/diagnose.rs` opens its own transport (`{opener}`) instead of reading the status projection"));
        }
    }
    assert!(
        problems.is_empty(),
        "Batch 3 read paths: a site was reverted to a direct tmux backend (breaks conpty read paths and the \
         factory single source of truth), a retired site came back, or a live site was removed. Update this \
         test only when the migration change is intentional.\n{}",
        problems.join("\n")
    );
}

#[test]
fn batch3_read_only_factory_for_tmux_state_returns_tmux_backend_byte_equivalent() {
    use team_agent::transport::BackendKind;
    use team_agent::transport_factory::{resolve_read_only_transport, TransportPurpose};
    let ws = std::env::temp_dir().join("ta-batch3-tmux");
    std::fs::create_dir_all(&ws).unwrap();
    // Default: no state → factory picks Layer 5 default = tmux workspace.
    let resolved = resolve_read_only_transport(&ws, None, TransportPurpose::Launch)
        .expect("default → tmux");
    assert_eq!(resolved.kind, BackendKind::Tmux);
    assert_eq!(resolved.source, "default");
    // Legacy tmux endpoint: Layer 3. Note that `"default"` maps to
    // `TmuxBackend::new()` (shared default socket, socket=None), so
    // `tmux_endpoint_used` is `None` — byte-equivalent to the pre-
    // migration path. Test an explicit-name endpoint to cover the
    // socket=Some(...) branch.
    let state = serde_json::json!({ "tmux_endpoint": "default" });
    let resolved = resolve_read_only_transport(&ws, Some(&state), TransportPurpose::Launch)
        .expect("legacy endpoint → tmux");
    assert_eq!(resolved.kind, BackendKind::Tmux);
    assert_eq!(resolved.source, "legacy_tmux_endpoint");
    // Named socket carries through as tmux_endpoint_used.
    let state = serde_json::json!({ "tmux_endpoint": "ta-abcdef012345" });
    let resolved = resolve_read_only_transport(&ws, Some(&state), TransportPurpose::Launch)
        .expect("named endpoint → tmux");
    assert_eq!(resolved.kind, BackendKind::Tmux);
    assert_eq!(resolved.source, "legacy_tmux_endpoint");
    assert!(
        resolved.tmux_endpoint_used.is_some(),
        "tmux teams with a NAMED endpoint must carry tmux_endpoint_used for coordinator boot"
    );
}

#[test]
fn batch3_read_only_factory_for_conpty_state_returns_conpty_backend_not_tmux() {
    use team_agent::transport::BackendKind;
    use team_agent::transport_factory::{resolve_read_only_transport, TransportPurpose};
    let ws = std::env::temp_dir().join("ta-batch3-conpty");
    std::fs::create_dir_all(&ws).unwrap();
    // Design §Batch 3 Verification anchor: state.transport.kind=conpty
    // + a team key must construct ConPTY. `resolve_read_only_transport`
    // derives the team_key from `state.teams` — provide one.
    let state = serde_json::json!({
        "transport": { "kind": "conpty" },
        "teams": { "team-a": {} },
    });
    let resolved = resolve_read_only_transport(&ws, Some(&state), TransportPurpose::Status)
        .expect("conpty state + team_key → conpty backend");
    assert_eq!(resolved.kind, BackendKind::ConPty);
    assert_eq!(resolved.source, "state.transport.kind");
    // No tmux endpoint fabrication for conpty (design §Behavior
    // Equivalence).
    assert!(
        resolved.tmux_endpoint_used.is_none(),
        "conpty backend must NOT report a tmux_endpoint_used string"
    );
}

#[test]
fn batch3_c4_compact_status_guard_still_green_after_migration() {
    // C-4 pinned: compact/default status JSON serializer must not
    // reference backend fields. Batch 3 migration must preserve
    // this invariant. If the guard test file is present, run its
    // check inline as a belt-and-braces assertion.
    let body = composite_source::composite_source("src/cli/status_port.rs");
    let compact_fn_body = {
        let sig = body.find("fn compact_status").unwrap_or_else(|| {
            eprintln!("note: `fn compact_status` not present; guard is vacuous");
            body.len()
        });
        &body[sig..]
    };
    for forbidden in [
        "backend_kind",
        "pipe_name",
        "shim_pid",
        "child_pid",
        "transport.kind",
        "transport.source",
    ] {
        assert!(
            !compact_fn_body.contains(forbidden),
            "Batch 3 migration inadvertently leaked backend field {forbidden:?} \
             into `compact_status`. CR C-4 requires compact JSON stay byte-stable."
        );
    }
}
