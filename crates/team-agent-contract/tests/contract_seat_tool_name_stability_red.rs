//! A contract seat's Team MCP server keeps one model-visible name across generations, so a resumed
//! restart neither changes the tool names in the seat's own history nor discards the provider's
//! prompt cache. Claude and Codex register the fixed `team_orchestrator`; Grok writes its entry into a
//! shared project file, so its entry name is per seat but stable across generations. The
//! per-generation server key stays the record identity and keeps differing per generation.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use team_agent_contract::contract::types::*;
use team_agent_contract::providers::{agy, claude, codex, grok_build};

fn owner(seat: &str, instance: &str, generation: u64) -> InstanceIdentity {
    InstanceIdentity {
        scope: ScopeId::new("scope").unwrap(),
        seat: SeatId::new(seat).unwrap(),
        instance: InstanceId::new(instance).unwrap(),
        generation: Generation(generation),
    }
}

fn generations() -> [InstanceIdentity; 3] {
    [owner("worker", "instance-1", 1), owner("worker", "instance-2", 2), owner("worker", "instance-3", 7)]
}

fn claude_adapter() -> claude::ClaudeAdapter {
    claude::ClaudeAdapter::new(claude::McpStdio {
        executable: "/fake/candidate".into(),
        arguments: vec!["contract-mcp".into(), "--seat".into(), "worker".into()],
        environment: BTreeMap::new(),
    })
    .unwrap()
}

fn codex_adapter() -> codex::CodexAdapter {
    codex::CodexAdapter::new(codex::McpStdio {
        executable: "/fake/candidate".into(),
        arguments: vec!["contract-mcp".into(), "--seat".into(), "worker".into()],
        environment: BTreeMap::new(),
    })
    .unwrap()
}

fn grok_adapter() -> grok_build::GrokAdapter {
    grok_build::GrokAdapter::new(grok_build::McpStdio {
        executable: "/fake/candidate".into(),
        arguments: vec!["contract-mcp".into()],
        environment: BTreeMap::new(),
    })
    .unwrap()
}

fn claude_names(identity: &InstanceIdentity) -> (Vec<String>, String) {
    let values: Vec<String> = claude_adapter()
        .mcp_arguments(identity)
        .unwrap()
        .into_iter()
        .map(|value| value.into_string().unwrap())
        .collect();
    assert_eq!(values[0], "--mcp-config");
    let config: serde_json::Value = serde_json::from_str(&values[1]).unwrap();
    let names = config["mcpServers"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(values[2], "--allowedTools");
    (names, values[3].clone())
}

fn codex_server_names(identity: &InstanceIdentity) -> Vec<String> {
    let values: Vec<String> = codex_adapter()
        .mcp_overrides(identity)
        .unwrap()
        .into_iter()
        .map(|value| value.into_string().unwrap())
        .collect();
    values
        .chunks(2)
        .map(|pair| {
            assert_eq!(pair[0], "-c");
            let rest = pair[1].strip_prefix("mcp_servers.").expect("every override names an MCP server");
            rest.split('.').next().unwrap().to_owned()
        })
        .collect()
}

fn grok_entry_name(identity: &InstanceIdentity) -> String {
    let request = grok_adapter().mcp_resource(identity.clone(), "/project".into()).unwrap();
    let text = String::from_utf8(request.contents).unwrap();
    let header = text.lines().next().unwrap();
    header
        .strip_prefix("[mcp_servers.")
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or_else(|| panic!("the first line is the entry table header: {text}"))
        .to_owned()
}

#[test]
fn r_claude_registers_team_orchestrator_in_every_generation() {
    for identity in generations() {
        let (names, allowed) = claude_names(&identity);
        assert_eq!(
            (names, allowed.as_str()),
            (vec!["team_orchestrator".to_owned()], "mcp__team_orchestrator"),
            "claude_tui: the owned server is registered as team_orchestrator and allowed as mcp__team_orchestrator \
             in generation {}, never under the per-generation key",
            identity.generation.0
        );
    }
}

#[test]
fn r_codex_overrides_name_team_orchestrator_in_every_generation() {
    for identity in generations() {
        let names = codex_server_names(&identity);
        assert!(!names.is_empty());
        assert!(
            names.iter().all(|name| name == "team_orchestrator"),
            "codex_tui: every -c override names mcp_servers.team_orchestrator in generation {}; got {names:?}",
            identity.generation.0
        );
    }
}

#[test]
fn r_grok_entry_name_is_stable_across_generations_of_one_seat() {
    let names: Vec<String> = generations().iter().map(grok_entry_name).collect();
    assert!(
        names.iter().all(|name| name == &names[0]),
        "grok_build: one seat's .grok/config.toml entry name is the same in every generation; got {names:?}"
    );
}

#[test]
fn g_grok_entry_name_is_per_seat_and_well_formed() {
    let worker = grok_entry_name(&owner("worker", "instance-1", 1));
    let peer = grok_entry_name(&owner("peer", "instance-1", 1));
    assert_ne!(worker, peer, "two Grok seats in one project never share an entry name");
    for name in [&worker, &peer] {
        let hex = name.strip_prefix("team_").expect("entry names start with team_");
        assert!(hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()), "team_ + 32 hex: {name}");
    }
}

#[test]
fn g_record_server_keys_still_differ_per_generation() {
    let [first, second, _] = generations();
    assert_ne!(claude::server_key(&first), claude::server_key(&second));
    assert_ne!(codex::server_key(&first), codex::server_key(&second));
    assert_ne!(grok_build::server_key(&first), grok_build::server_key(&second));
}

#[test]
fn r_agy_server_name_is_stable_across_generations_while_its_agent_is_per_generation() {
    let servers: Vec<String> = generations().iter().map(agy::server_name).collect();
    assert!(servers.windows(2).all(|pair| pair[0] == pair[1]), "agy_tui: the owned plugin server name is per seat, never per generation; got {servers:?}");
    let agents: Vec<String> = generations().iter().map(agy::agent_name).collect();
    assert!(agents[0] != agents[1] && agents[1] != agents[2] && agents[0] != agents[2], "agy_tui: each generation has its own owned agent; got {agents:?}");
    assert_ne!(agy::server_name(&owner("worker", "instance-1", 1)), agy::server_name(&owner("peer", "instance-1", 1)));
}
