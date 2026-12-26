//! M39 · backend:host-contract/codex-app-server-worker and the codex_app_server row of
//! backend:providers/a-role-documents-provider-name-routes-its-teammate-to-a-contract-leaf-or-the-legacy-runtime.
//!
//! The structured Codex member is selected only by the exact name `codex_app_server`, stays in
//! tmux, takes `cli_args` after its own arguments, and refuses the flags Team Agent manages and
//! the unregistered `args` field. The TUI leaf (`codex`, `codex_tui`) is the control and must keep routing unchanged.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "../../team-agent-contract/tests/support/mod.rs"]
mod support;

use std::path::Path;
use std::process::Command;
use team_agent::cli::QuickStartArgs;
use team_agent::contract_runtime::config::{
    read_team_with_user_source, ConfigError, RuntimeFamily, TeamConfig,
};
use team_agent::model::yaml::Value;

fn read_team(args: &QuickStartArgs) -> Result<Option<TeamConfig>, ConfigError> {
    read_team_with_user_source(args, || Ok(None))
}

fn fixture(team_md: &str) -> (support::Sandbox, QuickStartArgs) {
    let sandbox = support::Sandbox::new();
    let workspace = sandbox.parent.join("workspace");
    let args = QuickStartArgs {
        workspace: workspace.clone(),
        agents_dir: workspace.join("roles"),
        name: None,
        team_id: None,
        yes: false,
        json: true,
        detail: false,
        backend: None,
    };
    std::fs::create_dir_all(args.agents_dir.join("agents")).unwrap();
    std::fs::write(args.agents_dir.join("TEAM.md"), team_md).unwrap();
    (sandbox, args)
}

fn role(args: &QuickStartArgs, name: &str, front: &str) {
    std::fs::write(
        args.agents_dir.join("agents").join(format!("{name}.md")),
        format!("---\n{front}model: gpt-5.5\n---\nStructured worker duties.\n"),
    )
    .unwrap();
}

fn untouched(workspace: &Path) {
    for path in [".team", ".codex"] {
        assert!(
            !workspace.join(path).exists(),
            "routing is read-only: {path}"
        );
    }
}

#[test]
fn only_the_exact_name_selects_the_structured_codex_member() {
    let (_sandbox, args) = fixture("---\nname: demo\n---\nA bounded task.\n");
    role(&args, "structured", "provider: codex_app_server\n");
    role(&args, "tui", "provider: codex\n");
    let config = read_team(&args)
        .expect("valid roster")
        .expect("contract roster");
    let routes: Vec<_> = config
        .members
        .iter()
        .map(|m| (m.id.as_str(), m.provider.as_str(), m.runtime))
        .collect();
    assert!(
        routes.contains(&("structured", "codex_app_server", RuntimeFamily::Contract)),
        "{routes:?}"
    );
    assert!(
        routes.contains(&("tui", "codex_tui", RuntimeFamily::Contract)),
        "TUI control: {routes:?}"
    );
    untouched(&args.workspace);
}

#[test]
fn spelling_variants_never_select_the_structured_member() {
    for variant in ["Codex_App_Server", "codex_app_server ", "CODEX_APP_SERVER"] {
        let (_sandbox, args) = fixture("---\nname: demo\n---\nA bounded task.\n");
        role(&args, "w", &format!("provider: \"{variant}\"\n"));
        match read_team(&args) {
            Err(ConfigError::Invalid { field, .. }) => assert_eq!(field, "provider", "{variant:?}"),
            other => panic!(
                "{variant:?} must be recognised and refused, got {:?}",
                other.map(|c| c.map(|c| c.members))
            ),
        }
    }
    // An unregistered spelling is an ordinary legacy name, never the structured leaf.
    let (_sandbox, args) = fixture("---\nname: demo\n---\nA bounded task.\n");
    role(&args, "w", "provider: codex-app-server\n");
    if let Ok(Some(config)) = read_team(&args) {
        assert!(
            config
                .members
                .iter()
                .all(|m| m.provider != "codex_app_server"),
            "{:?}",
            config.members
        );
    }
}

#[test]
fn the_structured_member_takes_no_native_arguments() {
    for front in [
        "cli_args: [\"--listen\", \"unix:///tmp/x\"]\n",
        "args: [\"app-server\"]\n",
    ] {
        let (_sandbox, args) = fixture("---\nname: demo\n---\nA bounded task.\n");
        role(&args, "w", &format!("provider: codex_app_server\n{front}"));
        let outcome = read_team(&args);
        let text = match &outcome {
            Err(error) => error.to_string(),
            Ok(config) => panic!(
                "{front:?} must be refused, got {:?}",
                config.as_ref().map(|c| &c.members)
            ),
        };
        assert!(
            text.contains("args") || text.contains("unregistered native arguments"),
            "{front:?}: {text}"
        );
        untouched(&args.workspace);
    }
}

#[test]
fn the_structured_member_keeps_unmanaged_cli_args_in_order() {
    let (_sandbox, args) = fixture("---\nname: demo\n---\nA bounded task.\n");
    role(
        &args,
        "w",
        "provider: codex_app_server\ncli_args: [\"--m68-flag\", \"two words\", \"--m68-flag\"]\n",
    );
    let config = read_team(&args)
        .unwrap_or_else(|error| panic!("unmanaged cli_args are accepted: {error}"))
        .expect("contract roster");
    let saved = serde_json::to_value(&config.roles[0]).unwrap();
    assert_eq!(
        saved["cli_args"],
        serde_json::json!(["--m68-flag", "two words", "--m68-flag"])
    );
    untouched(&args.workspace);
}

#[test]
fn the_structured_member_requires_the_tmux_carrier() {
    let (_sandbox, mut args) = fixture("---\nname: demo\n---\nA bounded task.\n");
    role(&args, "w", "provider: codex_app_server\n");
    args.backend = Some("conpty".into());
    let text = match read_team(&args) {
        Err(error) => error.to_string(),
        Ok(config) => panic!(
            "a non-tmux backend must be refused, got {:?}",
            config.map(|c| c.members)
        ),
    };
    assert!(text.contains("tmux"), "{text}");
}

#[test]
fn the_compiler_records_the_leaf_without_team_effort_inheritance() {
    let (_sandbox, args) =
        fixture("---\nname: demo\nprovider_effort: high\n---\nA bounded task.\n");
    role(&args, "w", "provider: codex_app_server\n");
    let spec = team_agent::compiler::compile_team(&args.agents_dir).expect("compiles");
    let worker = &spec.get("agents").and_then(Value::as_list).unwrap()[0];
    assert_eq!(
        worker.get("provider").and_then(Value::as_str),
        Some("codex_app_server")
    );
    assert!(
        worker.get("effort").is_none(),
        "codex_app_server never inherits provider_effort"
    );
    untouched(&args.workspace);
}

#[test]
fn named_start_never_widens_cli_args_beyond_bare_pi() {
    let sandbox = support::Sandbox::new();
    let ws = sandbox.parent.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", &sandbox.parent)
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", &sandbox.parent)
        .env("TEAM_AGENT_TEST_TMP", &sandbox.parent)
        .current_dir(&ws)
        .args([
            "start",
            "echo",
            "--provider",
            "codex_app_server",
            "--model",
            "gpt-5.5",
            "--cli-args",
            "[\"--listen\",\"unix:///tmp/x\"]",
            "--json",
        ])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("cli-args") || text.contains("cli_args"),
        "the refusal names --cli-args: {text}"
    );
    assert!(
        !text.contains("unknown provider"),
        "codex_app_server is a known provider: {text}"
    );
    assert!(
        !ws.join(".team/runtime/state.json").exists(),
        "refused before any state: {text}"
    );
}
