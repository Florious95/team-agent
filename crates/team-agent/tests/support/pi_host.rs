#![allow(dead_code)]

/// Shell prefix that runs a scripted Pi as the pane's Pi process (see `pi_host.js`).
pub const PI_HOST: &str = concat!("node '", env!("CARGO_MANIFEST_DIR"), "/tests/support/pi_host.js' ");

/// As `PI_HOST`, for a seat the test launches itself: the command names the seat's session.
pub fn pi_host(session: &str) -> String {
    format!("{PI_HOST}pi --session-id {session} ")
}
