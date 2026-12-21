//! Provider-specific contract leaves; registration is owned by the host application.
pub mod agy;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod grok_build;
pub mod pi;

/// Only this exact worker ID uses an owned relay, not every ACP profile.
pub fn owned_relay_worker(id: &str) -> bool {
    id == codex::APP_SERVER
}
