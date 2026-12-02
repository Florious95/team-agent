//! CLI modules and shared command guidance.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::result_large_err, clippy::doc_overindented_list_items, clippy::doc_lazy_continuation, clippy::io_other_error)]

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use thiserror::Error;

// REUSE in-tree(只 import,不 redefine):
use crate::messaging::{self, TrustedSender};

pub(crate) const COMMS_BOUNDARY_TEXT: &str =
    "This checks terminal connection consistency only; it does not send a message or prove that a worker replied.";
pub(crate) const QUICK_START_REMINDER: &str = "Next: send a task, then wait for a pushed reply. Use team-agent status or team-agent inbox leader -n 3 only for a deliberate one-shot inspection; do not poll or inspect worker terminal content.";
pub(crate) const STATUS_REMINDER: &str =
    "Next: wait for a pushed reply. Use team-agent inbox leader -n 3 only for deliberate history review, not polling. Status is not proof of task completion; do not inspect worker terminal content.";

pub mod adapters;

mod guidance;
pub(crate) use guidance::{append_send_guidance, leader_claim_action, send_command, shell_quote};
#[cfg(test)]
pub(crate) use guidance::split_shell_argv;
mod arguments;
#[cfg(test)]
pub(crate) mod guidance_oracle;
mod intent;
#[cfg(unix)]
mod shutdown_socket;
pub mod attach_app_server_leader;
pub mod diagnose;
mod doctor_probe;
pub mod emit;
pub mod helpers;
pub mod leader;
pub mod leaders;
pub mod models;
pub mod named_address;
pub mod profile;
pub(crate) mod leader_prompt;
pub(crate) mod route;
pub mod send;
mod schedule;
pub(crate) mod spec;
pub(crate) mod triage;
pub mod types;

pub use adapters::*;
pub use attach_app_server_leader::*;
pub use emit::*;
pub use leader::*;
pub use leaders::*;
pub use profile::*;
pub use send::*;
pub use types::*;

pub(crate) use helpers::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::IsolatedHome;

#[cfg(test)]
#[path = "../../tests/support/hermetic.rs"]
mod hermetic_test_support;
pub mod status_port;

/// Shared team-creation, stop, restart, and explicit maintenance ports.
/// Agent creation/adoption/wake is owned by lifecycle::seat_start.
pub mod lifecycle_port;
pub mod grok_slot;
pub(crate) use grok_slot::grok_slot_report;

pub mod diagnose_port;
pub mod leader_port;
