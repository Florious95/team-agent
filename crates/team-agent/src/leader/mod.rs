//! Leader ownership, pane binding, lease transitions and recovery.

#![allow(dead_code, unused_imports)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

// ── REUSE: 既有 typed 地基(不重定义)──────────────────────────────────────────
// model::ids — leader 身份/owner epoch newtypes(§3)。
use crate::model::ids::{LeaderSessionUuid, OwnerEpoch, TeamKey};
// provider — turn state 穷尽枚举(unknown≠idle 命门)+ provider 归一 + bug-085 None 漏穿。
use crate::provider::{Provider, RolloutPath};
// transport — pane 寻址 / 后端无关 PaneInfo(身份/rebind 地基)。
use crate::transport::{PaneId, SessionName, Target, WindowName};
// state — owner-gate caller 身份 + first-time binding + identity 派生 + projection。
use crate::state::owner_gate::CallerIdentity;
use crate::state::StateError;

// ── REUSE-by-reference(签名引用,实际复用既有自由函数,不在此重声明)──────────────
// state::identity::{apply_first_time_leader_binding, leader_env_exports,
//                   validate_leader_uuid_from_targets, caller_identity_from_env,
//                   identity_machine_fingerprint, identity_os_user}
// state::projection::{team_state_key, select_runtime_state}
// state::owner_gate::{check_team_owner, workspace_paths_match, PaneLivenessProbe}
// model::ids::LeaderSessionUuid::derive  (== Python derive_leader_session_uuid)
// event_log::EventLog (write/tail)

// ── submodules(by responsibility) ──────────────────────────────────────────
pub(crate) mod addressing;
mod helpers;
pub mod lease;
mod occupancy;
pub mod owner_bind;
pub mod provider_attribution;
pub mod prompt;
pub mod registry;
pub(crate) mod registry_sweep;
#[cfg(unix)]
mod attach_events;
pub mod start;
pub mod types;

// ── RE-EXPORT INVARIANT:每个先前 root-visible 项原路径不变 ────────────────────
pub use lease::*;
pub use owner_bind::*;
pub(crate) use provider_attribution::*;
pub use start::*;
pub use types::*;
// 私有 helper(原 module-private,现 pub(crate) 跨子模块复用)按原可达性再导出。
pub(crate) use helpers::*;

#[cfg(test)]
mod tests;
