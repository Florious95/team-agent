//! T7 Slice 2 — byte parity lock for the CLI branches the physical split and the
//! legacy excision touch, which `wp_t7_cli_golden` does not already pin
//! (`.team/artifacts/t7-slice2/DEV-PLAN.md` §7.1 File B).
//!
//! Rows were recorded once on baseline `91e53a1d4` (byte-identical across three
//! recordings) and are replayed through the frozen `fixtures/wp_t7/harness.rs`.
//! Each row pins argv, exit code, both raw streams and the whole-sandbox delta.
//! Rows whose bytes depend on time, pids, the executable path or the host process
//! table are deliberately absent; §7.4 E2E covers those structurally.
//!
//! - doctor flag matrix: the `cmd_doctor` branches around the excised,
//!   unreachable default-doctor branch (§3.1, X1–X4);
//! - the `dispatch_prepared` empty-payload guard and the dead
//!   `add-agent` / `start-agent` names (X9, §3.3);
//! - `dispatch_machine` past its parser;
//! - verbatim-moved lifecycle/leader port refusals.
//!
//! The §4 I-6 seam lock lives here too: every external `team_agent::cli::…` path
//! the integration tests rely on must keep resolving.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "fixtures/wp_t7/harness.rs"]
mod harness;

use harness::{Group, Sandbox};
use std::fs;
use std::path::Path;

// §4 I-6 seam lock: these imports are the assertion (compile failure = lost seam).
use team_agent::cli::diagnose_port::fix_schema;
use team_agent::cli::emit::__test_command_help;
use team_agent::cli::leader_port::claim_leader;
use team_agent::cli::lifecycle_port::{
    collect_state_leader_anchor_pane_ids, restart_value, shutdown, shutdown_with_transport,
};
use team_agent::cli::status_port::status_scoped;
use team_agent::cli::{cmd_doctor, run, CmdOutput, CmdResult, DoctorArgs, ExitCode, QuickStartArgs};

fn group() -> Group {
    Group::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/t7s2/parity.json"))
}

/// A recorded runtime for agent `worker` in a workspace path that needs shell
/// quoting (space + apostrophe). Byte-identical to the recorder's seed.
fn team_sandbox() -> Sandbox {
    let sandbox = Sandbox::new();
    let runtime = sandbox.workspace().join("it's a ws/.team/runtime");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(
        runtime.join("state.json"),
        r#"{"active_team_key": "alpha", "teams": {"alpha": {"status": "alive", "agents": {"worker": {"status": "running", "provider": "fake", "agent_id": "worker"}}}}}"#,
    )
    .unwrap();
    sandbox
}

#[test]
fn i6_public_cli_seam_paths_resolve() {
    let _ = fix_schema;
    let _ = __test_command_help;
    let _ = claim_leader;
    let _ = collect_state_leader_anchor_pane_ids;
    let _ = restart_value;
    let _ = shutdown;
    let _ = shutdown_with_transport;
    let _ = status_scoped;
    let _ = cmd_doctor;
    let _ = run;
    let _: Option<(CmdOutput, CmdResult, DoctorArgs, ExitCode, QuickStartArgs)> = None;
}

#[test]
fn p1_cli_parity_rows_match_the_baseline_bytes() {
    let mut g = group();
    for argv in [
        &["doctor", "--fix", "--json"][..],
        &["doctor", "--fix"],
        &["doctor", "--gate", "bogus", "--json"],
        &["doctor", "--gate", "bogus"],
        &["doctor", "--fix-schema", "--json"],
        &["doctor", "--fix-schema"],
        &["doctor", "--gate", "orphans", "--fix", "--json"],
        &["doctor", "--comms", "--json"],
        &["doctor", "--gate", "comms", "--json"],
        &["send", "--json"],
        &["inbox", "--json"],
        &["stop-agent", "--json"],
        &["reset-agent", "--json"],
        &["clone-agent", "--json"],
        &["fork-agent", "--json"],
        &["remove-agent", "--json"],
        &["profile", "--json"],
        &["add-agent", "--json"],
        &["start-agent", "--json"],
        &["attach-app-server-leader", "--json"],
    ] {
        g.check(&Sandbox::new(), argv);
    }
    g.check(&team_sandbox(), &["agent", "reset", "worker", "--workspace", "./it's a ws", "--json"]);
    g.check(&Sandbox::new(), &["leaders", "--prune", "--dry-run", "--json"]);
    g.finish();
}
