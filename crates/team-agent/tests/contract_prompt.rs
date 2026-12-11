//! Content preservation is deterministic evidence, not native consumption.
#![cfg(unix)]
#[path = "../../team-agent-contract/tests/support/mod.rs"]
mod support;
use team_agent::cli::QuickStartArgs;
use team_agent::contract_runtime::{config::read_team_with_user_source, prompt::*};
use team_agent_contract::host::digest;

#[test]
fn all_four_layers_retain_whole_documents_and_exact_hash_ranges() {
    let sandbox = support::Sandbox::new();
    let workspace = sandbox.parent.join("project");
    let team_dir = workspace.join("roles");
    std::fs::create_dir_all(team_dir.join("agents")).unwrap();
    let user_path = sandbox.parent.join("user instructions 中文.md");
    let user = "USER-FIRST\r\nUser middle 'quote' 中文\r\nUSER-LAST\r\n\r\n";
    let project = "PROJECT-FIRST\nProject middle\nPROJECT-LAST\n";
    let role = "---\r\nprovider: kiro\r\nmodel: claude-sonnet-4.5\r\ndangerously_skip_permissions: true\r\n---\r\nROLE-FIRST\r\nRole middle\r\nROLE-LAST\r\n";
    let team = "---\nname: exact\ninstruction_files:\n  - 'extra 中文.md'\ninstructions: Inline team instruction\n---\nTEAM-FIRST\nTeam middle\nTEAM-LAST\n";
    let extra = "EXTRA-FIRST\nExtra middle\nEXTRA-LAST\n";
    std::fs::write(&user_path, user).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), project).unwrap();
    std::fs::write(team_dir.join("agents/worker.md"), role).unwrap();
    std::fs::write(team_dir.join("TEAM.md"), team).unwrap();
    std::fs::write(team_dir.join("extra 中文.md"), extra).unwrap();
    let args = QuickStartArgs {
        workspace: workspace.clone(),
        agents_dir: team_dir,
        name: None,
        team_id: None,
        yes: false,
        json: true,
        detail: false,
        backend: None,
    };
    let config = read_team_with_user_source(&args, || Source::read(&user_path).map(Some))
        .unwrap()
        .unwrap();
    let prompt = &config.roles[0].prompt;
    assert_eq!(
        prompt.sources.iter().map(|s| s.layer).collect::<Vec<_>>(),
        vec![
            Layer::UserGlobal,
            Layer::Project,
            Layer::Role,
            Layer::TeamExplicit,
            Layer::TeamExplicit
        ]
    );
    for (receipt, original) in prompt
        .sources
        .iter()
        .zip([user, project, role, team, extra])
    {
        assert_eq!(&prompt.text[receipt.start..receipt.end], original);
        assert_eq!(receipt.bytes, original.len());
        assert_eq!(receipt.sha256, digest(original.as_bytes()));
    }
    assert_eq!(prompt.sha256, digest(prompt.text.as_bytes()));
    assert_eq!(std::fs::read_to_string(&user_path).unwrap(), user);
    assert_eq!(
        std::fs::read_to_string(workspace.join("AGENTS.md")).unwrap(),
        project
    );
    assert!(!workspace.join(".kiro").exists());
    assert!(!workspace.join(".team").exists());
}

#[test]
fn implicit_pi_instructions_are_local_to_pi_in_a_mixed_roster() {
    // Re-exec in an isolated HOME: no mutation of this test process's environment.
    const CHILD: &str = "PROMPT_SOURCE_CHILD_HOME";
    if std::env::var_os(CHILD).is_none() {
        let sandbox = support::Sandbox::new();
        let home = &sandbox.parent;
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        std::fs::write(home.join(".pi/agent/AGENTS.md"), "implicit-pi-marker").unwrap();
        std::fs::write(home.join("general.md"), "selected-user-marker").unwrap();
        for explicit in [true, false] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "implicit_pi_instructions_are_local_to_pi_in_a_mixed_roster", "--nocapture"])
                .env(CHILD, home).env("HOME", home).env_remove("TEAM_AGENT_USER_INSTRUCTIONS");
            if explicit { cmd.env("TEAM_AGENT_USER_INSTRUCTIONS", home.join("general.md")); }
            assert!(cmd.status().unwrap().success(), "explicit global selection: {explicit}");
        }
        return;
    }
    let home = std::path::PathBuf::from(std::env::var_os(CHILD).unwrap());
    let ws = home.join("project");
    let roster = ws.join("roster");
    std::fs::create_dir_all(roster.join("agents")).unwrap();
    std::fs::write(roster.join("TEAM.md"), "---\nname: mixed\n---\nteam-marker\n").unwrap();
    std::fs::write(ws.join("AGENTS.md"), "project-marker").unwrap();
    for (id, provider) in [("p", "pi_tui"), ("c", "codex"), ("a", "claude_tui")] {
        std::fs::write(roster.join(format!("agents/{id}.md")), format!("---\nprovider: {provider}\nmodel: fixture/model\n---\nrole-{id}\n")).unwrap();
    }
    let args = QuickStartArgs { workspace: ws, agents_dir: roster, name: None, team_id: None,
        yes: false, json: true, detail: false, backend: None };
    let cfg = team_agent::contract_runtime::config::read_team(&args).unwrap().unwrap();
    assert_eq!(cfg.roles.len(), 3);
    let explicit = std::env::var_os("TEAM_AGENT_USER_INSTRUCTIONS").is_some();
    let mut mismatches = Vec::new();
    for r in cfg.roles {
        let id = r.id.as_str();
        let prompt = r.prompt.text;
        assert!(prompt.contains("project-marker") && prompt.contains("team-marker") && prompt.contains(&format!("role-{id}")));
        assert_eq!(prompt.contains("selected-user-marker"), explicit, "explicit source: {id}");
        let found = prompt.contains("implicit-pi-marker");
        if found != (!explicit && id == "p") { mismatches.push((id.to_owned(), found)); }
    }
    assert!(mismatches.is_empty(), "wrong Pi-home inclusion (role, present): {mismatches:?}");
}

#[test]
fn fixed_contract_prompts_use_send_message_in_all_communication_modes() {
    // Contract-role L2 (ruling 2026-12-05): the three-sentence teammate core with the
    // logical names, one blank line, the advertised-names notice, then the layers.
    use team_agent::communication_mode::CommunicationMode;
    let role = Source {
        path: "role.md".into(),
        contents: "Ordinary teammate instructions.".into(),
    };
    let s1 = "You are Team Agent worker `worker` (role `developer`), a teammate in a persistent team, not a disposable sub-agent; teammates see and review your work.";
    let s3 = "Reply only to actionable requests or task messages, never to pure ACKs, and go silent only after reporting.";
    let notice = "send_message and get_team_status are logical names; call them by the names your MCP client advertises.";
    for mode in CommunicationMode::ALL.iter().copied() {
        let s2 = match mode {
            CommunicationMode::LeaderCentric => "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with send_message(to='leader', content='...') (peers: to='<agent_id>' or '*'; optional: get_team_status()).",
            CommunicationMode::Orchestrated => "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with send_message(content='...') on the task's declared channel (optional: get_team_status()).",
        };
        let prompt = assemble("worker", "developer", mode, None, None, &role, &[]).unwrap();
        assert!(!prompt.text.contains("report_result"), "contract-role L2: never report_result");
        assert_eq!(
            prompt.text,
            format!(
                "{s1} {s2} {s3}\n\n{notice}\n\n# Team Agent instruction layer: Role\n\nOrdinary teammate instructions."
            ),
            "contract-role L2 State/Branches ({}): the fixed text is exactly the core and the notice, followed by the instruction layers",
            mode.as_str()
        );
    }
}

#[test]
fn no_contract_role_does_not_resolve_user_or_project_policy() {
    let sandbox = support::Sandbox::new();
    let team = sandbox.parent.join("roles");
    std::fs::create_dir_all(team.join("agents")).unwrap();
    std::fs::write(
        team.join("agents/worker.md"),
        "---\nprovider: pi\n---\nUnchanged legacy role\n",
    )
    .unwrap();
    let args = QuickStartArgs {
        workspace: sandbox.parent.clone(),
        agents_dir: team,
        name: None,
        team_id: None,
        yes: false,
        json: true,
        detail: false,
        backend: None,
    };
    assert!(read_team_with_user_source(&args, || panic!(
        "legacy routing must not load new user policy"
    ))
    .unwrap()
    .is_none());
}

#[test]
fn missing_explicit_files_and_oversize_sources_fail_instead_of_being_dropped() {
    let sandbox = support::Sandbox::new();
    let large = sandbox.parent.join("large.md");
    std::fs::write(&large, vec![b'x'; MAX_PROMPT_BYTES + 1]).unwrap();
    assert!(Source::read(&large).is_err());
    let team = Source {
        path: sandbox.parent.join("TEAM.md"),
        contents: "Team instructions\n".into(),
    };
    let meta = team_agent::model::yaml::loads("instructions:\n  - missing.md\n").unwrap();
    assert!(team_sources(&team, &meta).is_err());
    let role = Source {
        path: sandbox.parent.join("role.md"),
        contents: "x".repeat(MAX_PROMPT_BYTES),
    };
    assert!(assemble("worker", "role", Default::default(), None, None, &role, &[]).is_err());
}
