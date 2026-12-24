//! Registered for exact-name routing only. No launch authority yet.
use super::{unverified, StructuredLeaf};

pub const ID: &str = "claude_stream";
pub static LEAF: StructuredLeaf = unverified(ID, "claude", "claude_stream launch is unverified");
