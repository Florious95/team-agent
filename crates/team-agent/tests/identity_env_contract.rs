//! A worker gets its own runtime binding, never an ambient credential.
use std::path::Path;
use team_agent::layout::worker_env::worker_spawn_env;

#[test]
fn neither_parent_nor_new_seat_identity_is_exported() {
    let fields = [
        "TEAM_AGENT_ID",
        "TEAM_AGENT_AGENT_ID",
        "TEAM_AGENT_OWNER_TEAM_ID",
        "TEAM_AGENT_WORKSPACE",
        "TEAM_AGENT_AUTH_MODE",
        "TEAM_AGENT_TEAM_ID",
        "TEAM_AGENT_LEADER_BYPASS",
        "TEAM_AGENT_LEADER_SESSION_UUID",
        "TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE",
        "TEAM_AGENT_LEADER_PROVIDER",
        "TEAM_AGENT_LEADER_PANE_ID",
        "TEAM_AGENT_CALLER_PROVIDER",
        "TEAM_AGENT_CALLER_PANE_ID",
        "TEAM_AGENT_CALLER_TMUX_ENDPOINT",
        "TEAM_AGENT_MCP_LEADER_UUID",
        "TEAM_AGENT_MACHINE_FINGERPRINT",
        "TEAM_AGENT_MCP_AUTO_APPROVE",
        "TMUX",
        "TMUX_PANE",
    ];
    for inherited in [false, true] {
        let mut parent = vec![("LANG".to_owned(), "C".to_owned())];
        if inherited {
            parent.extend(fields.map(|key| (key.to_owned(), "obsolete".to_owned())));
        }
        let pane = worker_spawn_env(
            parent,
            Path::new("/ws"),
            "alpha",
            Some("team-alpha"),
            Some("subscription"),
        );
        assert_eq!(pane.get("LANG").map(String::as_str), Some("C"));
        let leaked: Vec<_> = fields
            .iter()
            .filter(|key| pane.contains_key(**key))
            .collect();
        assert!(leaked.is_empty(), "framework identity exported: {leaked:?}");
    }
}
