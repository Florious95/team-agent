#![allow(dead_code)]

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct AllowedStateSaveCall {
    pub path: &'static str,
    pub containing_fn: &'static str,
    pub callee_family: &'static str,
    pub intent: &'static str,
    pub migration_phase: &'static str,
    pub reason: &'static str,
    pub evidence_line: usize,
}

// Tracks the ALLOWED rows below (26 since Stage 3 retired the four reapply
// callsites; 14 since H4-7 routed the team-scoped save through one locked path
// and its 12 direct save-family callsites vanished from
// `save_team_scoped_state_with_merge_options`). HARD1 fails if this count rises
// above the frozen 26-row snapshot;
// the external-writer subset is ratcheted DOWN separately (never up) — see the
// FROZEN_G0_ROW_KEYS extension predicate.
pub const BASELINE_DIRECT_SAVE_COUNT: usize = 14;

macro_rules! allow {
    ($path:literal, $fn:literal, $callee:literal, $intent:literal, $phase:literal, $line:literal) => {
        AllowedStateSaveCall {
            path: $path,
            containing_fn: $fn,
            callee_family: $callee,
            intent: $intent,
            migration_phase: $phase,
            reason: concat!($path, "::", $fn, " => ", $intent),
            evidence_line: $line,
        }
    };
}

pub const ALLOWED_STATE_SAVE_CALLS: &[AllowedStateSaveCall] = &[
    allow!(
        "state/persist.rs",
        "save_runtime_state",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        207
    ),
    allow!(
        "state/persist.rs",
        "save_runtime_state_with_lifecycle_topology_authority",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        234
    ),
    // leader-inbound receiver-authority merge (slice2b/leader-inbound evolution):
    // a repository-internal authority helper in the SAME family as
    // `save_runtime_state_with_lifecycle_topology_authority` above — called ONLY
    // via `StateWriteIntent::{ClaimLeader,LeaderStartBinding}` dispatch
    // (repository.rs:386/394), `is_external_writer("state/persist.rs") == false`.
    // Its G0 extension is governed by the extension predicate documented at the
    // FROZEN_G0_ROW_KEYS header: internal-extensible authority helpers may grow
    // with repository evolution; the external 38->0 ratchet is untouched.
    allow!(
        "state/persist.rs",
        "save_runtime_state_with_receiver_authority",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        216
    ),
    allow!(
        "state/persist.rs",
        "save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        244
    ),
    allow!(
        "state/persist.rs",
        "save_runtime_state_with_deleted_agents",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        259
    ),
    allow!(
        "state/persist.rs",
        "save_runtime_state_with_team_tombstoned_agents",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        268
    ),
    allow!(
        "state/persist.rs",
        "save_runtime_state_with_team_tombstone_lifecycle_topology_authority",
        "save_runtime_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        284
    ),
    allow!(
        "state/persist.rs",
        "load_runtime_state",
        "save_runtime_state",
        "repository_internal",
        "repository_internal",
        1127
    ),
    allow!(
        "state/projection.rs",
        "save_team_scoped_state",
        "save_team_scoped_state_with_deleted_agents",
        "repository_internal",
        "repository_internal",
        647
    ),
    allow!(
        "state/projection.rs",
        "save_team_scoped_state_with_deleted_agents",
        "save_team_scoped_state_with_merge_exceptions",
        "repository_internal",
        "repository_internal",
        675
    ),
    allow!(
        "state/projection.rs",
        "save_team_scoped_state_with_tombstone_lifecycle_topology_authority",
        "save_team_scoped_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        683
    ),
    allow!(
        "state/projection.rs",
        "save_team_scoped_state_with_lifecycle_topology_authority",
        "save_team_scoped_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        691
    ),
    allow!(
        "state/projection.rs",
        "save_team_scoped_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
        "save_team_scoped_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        700
    ),
    allow!(
        "state/projection.rs",
        "save_team_scoped_state_with_merge_exceptions",
        "save_team_scoped_state_with_merge_options",
        "repository_internal",
        "repository_internal",
        716
    ),
];
