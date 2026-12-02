//! Legacy metadata inspection/cleanup and native host helpers.
//! M3 retired the coordinator actuator: no startup API, daemon loop, or tick engine remains.
//! Timed work belongs to `station::agenda`; native PTY hosting is not a coordination service.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

// Windows-only shim lifecycle manager (the shim binary
// exists only on Windows; Unix uses tmux). Cfg-gated at the module
// level so callers can `crate::coordinator::conpty_shim::...`
// uniformly on Windows and get a compile error (rather than a
// silent no-op) on Unix — Unix code paths never reach for the shim.
#[cfg(windows)]
pub mod conpty_shim;
pub mod health;
mod metadata;
pub mod observation;
pub mod types;

// Preserve passive metadata/host interfaces during the staged migration.
pub use health::{
    coordinator_health, coordinator_meta_path, coordinator_pid_path, legacy_coordinator_value,
    pid_is_running, retire_legacy_coordinator, retire_legacy_coordinator_for_status,
    stop_coordinator, write_coordinator_metadata,
};
pub use metadata::{
    coordinator_metadata_mismatch_reason, coordinator_metadata_ok,
    current_coordinator_binary_identity, read_coordinator_metadata,
};
pub(crate) use observation::probe_host_boot_id;
pub use observation::read_coordinator_heartbeat;
pub use types::{
    CoordinatorBinaryIdentity, CoordinatorBinaryIdentityRelation, CoordinatorHealthStatus,
    CoordinatorMetadata, CoordinatorMetadataMismatchReason, HealthReport, MetadataSource,
    OrphanReason, Pid, SchemaHealth, StopError, StopOutcome, StopReport, WorkspacePath,
    PROTOCOL_VERSION,
};
#[cfg(test)]
mod tests;
