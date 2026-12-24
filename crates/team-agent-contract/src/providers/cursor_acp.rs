//! Registered for exact-name routing only. No launch authority yet.
use super::{unverified, StructuredLeaf};

pub const ID: &str = "cursor_acp";
pub static LEAF: StructuredLeaf = unverified(ID, "agent", "cursor_acp launch is unverified");
