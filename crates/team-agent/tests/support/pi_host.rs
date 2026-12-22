/// Shell prefix that runs a scripted Pi as the pane's Pi process (see `pi_host.js`).
pub const PI_HOST: &str = concat!("node '", env!("CARGO_MANIFEST_DIR"), "/tests/support/pi_host.js' ");
