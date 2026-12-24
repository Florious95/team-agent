//! Runtime state persistence, identity, ownership and team projections.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub(crate) mod abnormal_watch;
pub(crate) mod caller;
pub mod identity;
// Stage 0 of identity-boundary unified plan (architect direction 2026-06-23):
// shared identity primitives. Pure additive — Stage 1+ consume these.
pub mod identity_keys;
pub mod owner_gate;
pub(crate) mod node_owner;
// Stage 2 of identity-boundary unified plan: single read entry point for
// `team_owner` lookups. Stage 3 will migrate writers; Stage 5 will swap
// the data source to per-team canonical state without touching call sites.
pub mod ownership;
pub mod paths;
pub mod persist;
pub mod projection;
pub mod repository;
pub(crate) mod roster_siblings;
pub mod selector;
pub(crate) mod typed_view;

use serde_json::Value;
use thiserror::Error;

///
/// Python 真值语义(`null`/`false`/`0`/`""`/`[]`/`{}` → false),`state` 模块共用。
pub(crate) fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[derive(Debug, Error)]
pub enum StateError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error(
        "{0} is locked by another team-agent process; serialize team-agent {0} calls and retry"
    )]
    Locked(String),
    #[error("state save failed: {0}")]
    SaveFailed(String),
    #[error("state save conflict: {0}")]
    SaveConflict(String),
    /// `select_runtime_state` team 选择失败(`team_agent.errors.RuntimeError` 等价):
    /// 歧义 / 未找到。携带的 `String` == Python `str(exc)`(供 `resolve_team_scoped_state`
    /// 透传为 `team_target_unresolved` 的 `error` 字段)。
    #[error("{0}")]
    TeamSelect(String),
    /// identity 派生失败(leader_session_uuid 输入含 NUL,`derive_leader_session_uuid`
    /// raise ValueError 等价)。文件系统拒绝 NUL,实践中不会触发。
    #[error("identity: {0}")]
    Identity(#[from] crate::model::errors::ModelError),
}
