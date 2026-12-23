//! Send RED: short in-team names and fully-qualified logical names are co-equal TO forms.

#![allow(clippy::expect_used)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;


#[test]
fn cli_help_names_and_examples_short_recipient_and_explicit_scope() {
    let help = team_agent::cli::emit::__test_command_help(Some("send"));
    for text in [
        "team-agent send <agent>",
        "agent name",
        "--workspace",
        "--team",
        "--mailbox",
    ] {
        assert!(
            help.contains(text),
            "public send guidance missing {text:?}: {help}"
        );
    }
    assert!(!help.contains("<workspace>::<team>/<agent>"));
    assert!(
        help.lines().any(|line| {
            line.starts_with("team-agent send ")
                && line.contains("--workspace")
                && line.contains("--team")
        }),
        "public send must include a scoped short-name example: {help}"
    );
}

#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

/// M32: the cross-workspace leader example works once leader scope no longer blocks send.
#[test]
fn m32_cli_help_shows_a_cross_workspace_leader_example() {
    let help = team_agent::cli::emit::__test_command_help(Some("send"));
    let examples: Vec<&str> = help.lines().filter(|line| line.starts_with("team-agent send ")).collect();
    assert_eq!(
        examples,
        [
            "team-agent send worker 'Calculate 245 * 37 and reply to the leader.'",
            "team-agent send worker 'Review the changes' --workspace . --team help-demo",
            "team-agent send leader 'Status update from my team' --workspace ../other-project --team other-team",
            "team-agent send worker 'Read this when next available' --mailbox",
            "team-agent send worker --stdin <<'EOF'",
        ],
        "{help}"
    );
    assert!(!help.contains("::"), "{help}");
}
