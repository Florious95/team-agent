//! prompt-slim RED (Issue #520; ruling 2026-12-05).
//!
//! Spawned-teammate prompt contract: the legacy worker prompt opens with exactly
//! three sentences joined by single spaces (the teammate core), then the role body
//! after one blank line; nothing else is fixed text. A contract role gets the same
//! core written with the logical names, then one advertised-names notice, then its
//! instruction layers. A seat started by name with no prompt gets no generated
//! body, on the legacy and the contract route alike. The expected bytes are written
//! out here rather than taken from the product.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::communication_mode::CommunicationMode;
use crate::contract_runtime::prompt::{assemble, Source};
use crate::lifecycle::role_config::RoleConfigPatch;
use crate::lifecycle::seat_start::{resolve, StartRequest};
use crate::lifecycle::worker_command_context::{compile_worker_system_prompt, WorkerCommandAgent};
use crate::model::enums::Provider;
use crate::model::ids::AgentId;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const S1_TAIL: &str =
    "a teammate in a persistent team, not a disposable sub-agent; teammates see and review your work.";
const S3: &str = "Reply only to actionable requests or task messages, never to pure ACKs, and go silent only after reporting.";
const NOTICE: &str = "send_message and get_team_status are logical names; call them by the names your MCP client advertises.";
const LOGICAL: (&str, &str) = ("send_message", "get_team_status");
const PROVIDERS: [Provider; 8] = [
    Provider::Claude,
    Provider::ClaudeCode,
    Provider::Codex,
    Provider::Copilot,
    Provider::GeminiCli,
    Provider::Grok,
    Provider::Pi,
    Provider::Fake,
];

fn names(provider: Provider) -> (&'static str, &'static str) {
    match provider {
        Provider::Claude | Provider::ClaudeCode => (
            "mcp__team_orchestrator__send_message",
            "mcp__team_orchestrator__get_team_status",
        ),
        Provider::Grok => (
            "team_orchestrator__send_message",
            "team_orchestrator__get_team_status",
        ),
        Provider::Pi => LOGICAL,
        Provider::Codex | Provider::Copilot | Provider::GeminiCli | Provider::Fake => (
            "team_orchestrator.send_message",
            "team_orchestrator.get_team_status",
        ),
    }
}

fn core_with(id: &str, role: &str, (send, status): (&str, &str), mode: CommunicationMode) -> String {
    let s2 = match mode {
        CommunicationMode::LeaderCentric => format!(
            "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {send}(to='leader') (peers: to='<agent_id>' or '*'; optional: {status}())."
        ),
        CommunicationMode::Orchestrated => format!(
            "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {send} on the task's declared channel (optional: {status}())."
        ),
    };
    format!("You are Team Agent worker `{id}` (role `{role}`), {S1_TAIL} {s2} {S3}")
}

fn core(id: &str, role: &str, provider: Provider, mode: CommunicationMode) -> String {
    core_with(id, role, names(provider), mode)
}

fn legacy_prompt(agent: serde_json::Value, provider: Provider) -> String {
    compile_worker_system_prompt(&WorkerCommandAgent::from_json(&agent, None, provider).unwrap())
        .unwrap()
}

fn scratch(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!(
        "worker-prompt-slim-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn role_body(text: &str) -> &str {
    text.strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(_, body)| body))
        .unwrap_or(text)
}

#[test]
fn legacy_prompt_is_exactly_the_core_then_the_body_for_every_mode_and_provider() {
    let dir = scratch("body-file");
    let file = dir.join("role.md");
    std::fs::write(&file, "File body line.").unwrap();
    for provider in PROVIDERS {
        for mode in CommunicationMode::ALL.iter().copied() {
            let core = core("worker_a", "Reviewer", provider, mode);
            let bare = legacy_prompt(
                serde_json::json!({"id": "worker_a", "role": "Reviewer", "communication_mode": mode.as_str()}),
                provider,
            );
            assert_eq!(
                bare, core,
                "spawned-teammate L2 State/Branches ({provider:?}/{}): with an empty body the prompt is exactly the three-sentence teammate core",
                mode.as_str()
            );
            let with_body = legacy_prompt(
                serde_json::json!({
                    "id": "worker_a",
                    "role": "Reviewer",
                    "communication_mode": mode.as_str(),
                    "system_prompt": {"inline": "Inline body.", "file": file.to_string_lossy()},
                }),
                provider,
            );
            assert_eq!(
                with_body,
                format!("{core}\n\nInline body.\n\nFile body line."),
                "spawned-teammate L2 State/Branches ({provider:?}/{}): the body follows the core after one blank line, inline then file",
                mode.as_str()
            );
        }
    }
}

#[test]
fn the_core_is_one_paragraph_without_headings_or_retired_text_and_modes_stay_exclusive() {
    for provider in PROVIDERS {
        for mode in CommunicationMode::ALL.iter().copied() {
            let prompt = legacy_prompt(
                serde_json::json!({"id": "worker_a", "role": "Reviewer", "communication_mode": mode.as_str()}),
                provider,
            );
            assert!(
                !prompt.contains('\n'),
                "spawned-teammate L2 State/Branches ({provider:?}/{}): the core is one paragraph; prompt={prompt:?}",
                mode.as_str()
            );
            for retired in [
                "#",
                "When asked about your role or identity",
                "descendant sub-teams",
                "team-agent start AGENT --team",
                "sender, task_id",
                "schema_version",
                "500/529",
                "report_result",
            ] {
                assert!(
                    !prompt.contains(retired),
                    "spawned-teammate L2 Boundary ({provider:?}/{}): no heading and no retired fixed text {retired:?}; prompt={prompt:?}",
                    mode.as_str()
                );
            }
            match mode {
                CommunicationMode::LeaderCentric => assert!(
                    !prompt.contains("declared channel"),
                    "spawned-teammate L2 Boundary: a leader_centric prompt never names a declared channel"
                ),
                CommunicationMode::Orchestrated => assert!(
                    !prompt.contains("to='leader'") && !prompt.contains("peers:"),
                    "spawned-teammate L2 Boundary: an orchestrated prompt never names to='leader'"
                ),
            }
        }
    }
}

#[test]
fn session_capture_still_reads_the_worker_id_from_legacy_and_contract_prompts() {
    use crate::provider::session_scan::common::embedded_team_agent_worker_id_from_text as embedded;
    for provider in PROVIDERS {
        let prompt = legacy_prompt(serde_json::json!({"id": "worker_a.v-2"}), provider);
        assert_eq!(
            embedded(&prompt).as_deref(),
            Some("worker_a.v-2"),
            "spawned-teammate L2 Boundary: sentence 1 keeps the identity marker that session capture reads ({provider:?})"
        );
    }
    let role = Source {
        path: "role.md".into(),
        contents: "Role.".into(),
    };
    for mode in CommunicationMode::ALL.iter().copied() {
        let prompt = assemble("worker_a.v-2", "developer", mode, None, None, &role, &[]).unwrap();
        assert_eq!(
            embedded(&prompt.text).as_deref(),
            Some("worker_a.v-2"),
            "contract-role L2: the core keeps the identity marker that session capture reads"
        );
    }
}

#[test]
fn contract_prompt_is_the_core_then_the_notice_then_every_layer_in_order() {
    let user = Source { path: "user.md".into(), contents: "USER".into() };
    let project = Source { path: "AGENTS.md".into(), contents: "PROJECT".into() };
    let role = Source { path: "role.md".into(), contents: "ROLE".into() };
    let team = [
        Source { path: "TEAM.md".into(), contents: "TEAM".into() },
        Source { path: "extra.md".into(), contents: "EXTRA".into() },
    ];
    for mode in CommunicationMode::ALL.iter().copied() {
        let prompt = assemble("worker_a", "Reviewer", mode, Some(&user), Some(&project), &role, &team).unwrap();
        let expected = format!(
            "{}\n\n{NOTICE}\n\n# Team Agent instruction layer: UserGlobal\n\nUSER\n\n# Team Agent instruction layer: Project\n\nPROJECT\n\n# Team Agent instruction layer: Role\n\nROLE\n\n# Team Agent instruction layer: TeamExplicit\n\nTEAM\n\n# Team Agent instruction layer: TeamExplicit\n\nEXTRA",
            core_with("worker_a", "Reviewer", LOGICAL, mode)
        );
        assert_eq!(
            prompt.text, expected,
            "contract-role L2 State/Branches ({}): core with logical names, one blank line, the notice, then one headed section per source in order",
            mode.as_str()
        );
        for (receipt, contents) in prompt.sources.iter().zip(["USER", "PROJECT", "ROLE", "TEAM", "EXTRA"]) {
            assert_eq!(&prompt.text[receipt.start..receipt.end], contents);
        }
    }
}

#[test]
fn fresh_and_restart_compile_the_same_prompt_bytes() {
    let spec = crate::model::yaml::loads(
        "id: worker_a\nrole: Reviewer\ncommunication_mode: orchestrated\nsystem_prompt:\n  inline: Review the change.\n",
    )
    .unwrap();
    let state = serde_json::json!({
        "id": "worker_a",
        "role": "Reviewer",
        "communication_mode": "orchestrated",
        "system_prompt": {"inline": "Review the change."},
    });
    for provider in PROVIDERS {
        let fresh = compile_worker_system_prompt(
            &WorkerCommandAgent::from_yaml(&spec, None, provider).unwrap(),
        )
        .unwrap();
        let restart = compile_worker_system_prompt(
            &WorkerCommandAgent::from_json(&state, None, provider).unwrap(),
        )
        .unwrap();
        assert_eq!(
            fresh, restart,
            "spawned-teammate L2 Expected Output: the same bytes on fresh launch and restart ({provider:?})"
        );
        assert_eq!(
            restart,
            format!(
                "{}\n\nReview the change.",
                core("worker_a", "Reviewer", provider, CommunicationMode::Orchestrated)
            ),
            "spawned-teammate L2 State/Branches: the restart prompt is the orchestrated core then the body ({provider:?})"
        );
    }
}

#[test]
fn a_name_only_seat_start_writes_no_generated_body_for_legacy_or_contract() {
    for provider in ["claude", "claude_tui"] {
        let workspace = scratch(&format!("name-only-{provider}"));
        let request = StartRequest {
            workspace: workspace.clone(),
            team: None,
            agent: AgentId::new("w2"),
            role_file: None,
            patch: RoleConfigPatch {
                provider: Some(provider.to_string()),
                model: Some("claude-haiku-5-5".to_string()),
                bypass: Some(true),
                ..RoleConfigPatch::default()
            },
            session: Default::default(),
        };
        let declaration = resolve(&request, None).unwrap();
        assert!(
            role_body(&declaration.text).trim().is_empty()
                && !declaration.text.contains("Follow the leader's instructions"),
            "spawned-teammate L2 Boundary ({provider}): no default body is generated for a seat started by name with no --prompt; role file={:?}",
            declaration.text
        );
        if provider == "claude" {
            let role = declaration
                .compiled
                .agent
                .get("role")
                .and_then(crate::model::yaml::Value::as_str)
                .unwrap_or("developer")
                .to_string();
            let prompt = compile_worker_system_prompt(
                &WorkerCommandAgent::from_yaml(&declaration.compiled.agent, Some("w2"), Provider::Claude)
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                prompt,
                core("w2", &role, Provider::Claude, CommunicationMode::LeaderCentric),
                "spawned-teammate L2 Boundary: a legacy name-only seat's prompt is the core alone"
            );
        } else {
            let team_dir = workspace.join("team");
            std::fs::create_dir_all(team_dir.join("agents")).unwrap();
            let team_text = "---\nname: current\n---\n";
            std::fs::write(team_dir.join("TEAM.md"), team_text).unwrap();
            std::fs::write(team_dir.join("agents/w2.md"), &declaration.text).unwrap();
            let args = crate::cli::QuickStartArgs {
                workspace: workspace.clone(),
                agents_dir: team_dir,
                name: None,
                team_id: None,
                yes: false,
                json: true,
                detail: false,
                backend: None,
            };
            let config = match crate::contract_runtime::config::read_team_with_user_source(&args, || Ok(None)) {
                Ok(Some(config)) => config,
                Ok(None) => panic!("routes L2: a claude_tui role must route to the contract runtime"),
                Err(error) => panic!(
                    "routes L2: a contract role body may be empty, so the name-only seat is admitted; got refusal {error}"
                ),
            };
            let role = &config.roles[0];
            assert_eq!(
                role.prompt.text,
                format!(
                    "{}\n\n{NOTICE}\n\n# Team Agent instruction layer: Role\n\n{}\n\n# Team Agent instruction layer: TeamExplicit\n\n{team_text}",
                    core_with("w2", &role.role, LOGICAL, CommunicationMode::LeaderCentric),
                    declaration.text
                ),
                "spawned-teammate L2 Boundary: a contract name-only seat's prompt is the core, the notice and its instruction layers"
            );
        }
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
