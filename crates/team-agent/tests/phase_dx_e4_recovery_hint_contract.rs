//! Phase-DX E4 RED contract: all-gone recovery short-circuit hints.
//!
//! References:
//! - plan `.team/artifacts/next-version-staged-plan.md` §4 E4 and §5 Phase-DX.
//! - CR `.team/artifacts/phase-dx-invariant-review.md` E4 supplements A/B/C.
//! - CR P0 red lines #4 and #6.
//!
//! Contract: diagnose/status may print actionable recovery text, but must not
//! execute hidden provider checks or recreate anything. Repeated broken-state
//! hints must be deduped.

#![allow(clippy::expect_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

#[path = "support/composite_source.rs"]
mod composite_source;
use std::path::Path;

// T7 Slice 2 (GM17, P1 adjudication), retired:
// - `e4_all_gone_status_diagnose_outputs_structured_advisory_hint`
// - `e4_broken_state_hint_events_are_deduped_by_team_and_class`
// Their markers (`broken_class`, `hint_action`, `dedupe_key`, `action_required`,
// `TEAM_SPEC_OR_RUNTIME_MISSING`) existed only in the cli/diagnose.rs legacy
// runtime-diagnosis chain. That chain was reachable solely from the
// default-doctor branch `cmd_doctor` can never take, so the binary could not emit
// them. The doctor default is `doctor_probe` (team-agent.doctor.v1). The census
// rows are set to must_survive 0 in tests/fixtures/stage3_test_census.tsv.

#[test]
fn e4_diagnose_status_do_not_spawn_provider_binaries() {
    for rel in ["src/cli/diagnose.rs", "src/cli/status_port.rs"] {
        let text = source(rel);
        let offenders = provider_spawn_lines(&text);
        assert!(
            offenders.is_empty(),
            "E4 RED guard: {rel} may print copy-paste hints but must not spawn provider binaries for health checks. Offenders: {offenders:?}"
        );
    }
}

fn provider_spawn_lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let compact = line.split_whitespace().collect::<String>();
            (compact.contains("Command::new(\"codex\")")
                || compact.contains("Command::new(\"claude\")")
                || compact.contains("Command::new(\"copilot\")")
                || compact.contains("process::Command::new(\"codex\")")
                || compact.contains("process::Command::new(\"claude\")")
                || compact.contains("process::Command::new(\"copilot\")"))
                && (compact.contains(".spawn(")
                    || compact.contains(".output(")
                    || compact.contains(".status("))
        })
        .map(ToOwned::to_owned)
        .collect()
}

fn source(rel: &str) -> String {
    composite_source::composite_source(rel)
}
