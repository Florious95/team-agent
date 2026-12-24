//! Registered for exact-name routing only. No launch authority yet.
use super::{unverified, StructuredLeaf};

pub const ID: &str = "grok_acp";
pub static LEAF: StructuredLeaf = unverified(ID, "grok", "grok_acp launch is unverified");
