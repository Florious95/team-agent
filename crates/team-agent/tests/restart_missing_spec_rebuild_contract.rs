//! P0-H4-2 (row R2, card H4#2): the shipped restart with a missing runtime specification.
//!
//! Contract (L2 `backend:continuity/a-team-restart-rebuilds-its-roster-from-the-role-documents-and-leaves-stopped-seats-stopped`,
//! Boundary Rules): the runtime specification is derived from the role documents. When it is
//! missing, the shipped restart selects the team from its runtime state and rebuilds the
//! specification from the role documents, as the canonical plan's restore step does; the
//! shipped entry and the library entry used by tests are one code path. A refusal never
//! offers, as its recovery, the command that was just refused.
//!
//! Black-box through the shipped binary (the shipped entry, not a test-only one), built-in
//! fake workers, an owned private tmux server and an owned fixture caller.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use team_agent::model::paths::runtime_spec_path;

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::*;

const TEAM: &str = "h4r2";

#[test]
fn shipped_restart_rebuilds_a_missing_runtime_spec_from_the_role_documents() {
    let ws = TestWorkspace::new("h4r2").with_fake_spec(&["alpha", "beta"]);
    let ws_str = ws.path().to_str().unwrap().to_string();
    let started = quick_start_fake(&ws, TEAM);
    assert!(
        quick_start_launched(&started),
        "fixture precondition: the fake team must start\nstdout={}\nstderr={}",
        started.stdout,
        started.stderr
    );
    let spec = runtime_spec_path(ws.path(), TEAM);
    assert!(spec.is_file(), "fixture precondition: start wrote the runtime spec at {}", spec.display());
    std::fs::remove_file(&spec).expect("fault: delete the derived runtime spec");
    assert!(ws.path().join("TEAM.md").is_file() && ws.path().join("agents/alpha.md").is_file());

    let out = run_ta(&ws, &["restart", &ws_str, "--team", TEAM, "--json"]);
    let combined = format!("{}\n{}", out.stdout, out.stderr);

    assert!(
        !combined.contains("active team spec not found") && !combined.contains("hint=run `team-agent restart`"),
        "R2 contract (a missing runtime spec is rebuilt from the role documents; a refusal never offers the refused \
         command as its recovery) violated: the shipped restart refused with the self-referential spec-not-found \
         hint\nexit={}\noutput={combined}",
        out.exit_code
    );
    assert!(
        spec.is_file(),
        "R2 contract: the shipped restart rebuilds {} from the role documents\nexit={}\noutput={combined}",
        spec.display(),
        out.exit_code
    );
    let receipt = out.json();
    assert!(
        restart_rebuild_completed(&receipt),
        "R2 contract: with the spec rebuilt, the restart proceeds and restarts the live seats\nexit={}\nreceipt={receipt}",
        out.exit_code
    );
    let agents = receipt["agents"].to_string();
    assert!(
        agents.contains("alpha") && agents.contains("beta"),
        "R2 contract: both seats are restarted after the rebuild; receipt={receipt}"
    );
}
