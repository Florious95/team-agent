//! Ready screens for fake provider CLIs. Check the startup classifier when building
//! each stub so a changed prompt fails immediately instead of restoring a 15 s poll.
#![allow(dead_code)]

use team_agent::provider::{
    classify_claude_startup_screen, classify_copilot_startup_screen, StartupScreenDecision,
};

/// Claude draws its input row between two full-width rules; a bare `❯` is not a composer.
pub const CLAUDE_READY: &str =
    "Claude Code\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n";
pub const COPILOT_READY: &str = "❯\n / commands · ? help\n";

pub fn claude_ready_printf() -> String {
    printf(CLAUDE_READY, classify_claude_startup_screen)
}

pub fn copilot_ready_printf() -> String {
    printf(COPILOT_READY, classify_copilot_startup_screen)
}

/// The caller supplies its own shell guard and trailing newline.
fn printf(screen: &str, classify: fn(&str) -> StartupScreenDecision) -> String {
    assert_eq!(
        classify(screen),
        StartupScreenDecision::Ready,
        "fake provider screen no longer classifies as Ready: {screen:?}"
    );
    format!("printf '{}'", screen.replace('\n', "\\n"))
}
