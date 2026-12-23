//! Coordinator-free business messaging. Frontends bind authority, then use one engine.
pub mod agenda;
pub mod codec;
pub mod seat_store;
pub(crate) mod projection;
pub mod send;
pub(crate) mod task_context;
