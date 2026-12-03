#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod error_guidance;
mod kill_audit;
mod quick_start_receipt;
mod start_receipt_capture_scope_red;
mod restart_receipt;
mod shutdown_closure;
#[cfg(unix)]
mod shutdown_socket;
