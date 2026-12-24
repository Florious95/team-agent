//! Per-agent boundary into the contract runtime. Existing provider internals
//! stay on their path, including mixed teams; a seat never has two executors.
//!
//! Selection/preflight is read-only. Physical operations require a validated
//! contract role and its real framework/native binding, not a provider guess.
#[cfg(unix)]
pub(crate) mod app_server;
pub mod backend;
pub mod commands;
pub mod config;
pub(crate) mod delivery;
pub mod discovery;
pub mod fork;
pub mod forward;
pub mod framework;
pub mod mcp;
pub mod prompt;
pub mod pump;
pub mod registry;
pub(crate) mod recovery;
mod structured_leaf;
pub(crate) use structured_leaf::admit as admit_structured;
mod workspace;
#[cfg(all(test, unix))]
mod tmuxdesk_leader_friction_red;
#[cfg(all(test, unix))]
mod phase1_recovery_red;
#[cfg(all(test, unix))]
mod start_by_name_seat_red;
pub(crate) mod seat_binding;
