//! Current help purity, executable examples, canonical start aliases and retirement guards.
//! Frozen catalog counts and legacy help-format assertions have been excised.
//! Equivalent real-machine isolation: HermeticTestEnv owns HOME/cwd and scrubs
//! all caller identities; native canaries belong only to each fixture.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

// T7 Slice 2 (GM18): spec.rs drops its file-level `#![allow(dead_code)]` (X8).
// This test compiles it standalone and reads only part of the catalog.
#[allow(dead_code)]
#[path = "../src/cli/spec.rs"]
mod catalog;
#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/human_catalog.rs"]
mod human_catalog;

use hermetic::HermeticTestEnv;
use human_catalog::RETIRED_COMMANDS as RETIRED;
use regex::Regex;
use serial_test::serial;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

// Named Phase1 catalog migration: four canonical lifecycle surfaces are public,
// plus read-only endpoint discovery (locate) and durable leader reminders (schedule).
const HUMAN: &[&str] = &[
    "start",
    "stop",
    "team",
    "agent",
    "send",
    "schedule",
    "status",
    "models",
    "restart",
    "add-agent",
    "start-agent",
    "stop-agent",
    "reset-agent",
    "claim-leader",
    "takeover",
    "attach-leader",
    "codex",
    "claude",
    "copilot",
    "grok",
    "pi",
    "kiro",
    "locate",
    "leaders",
    "doctor",
    "remove-agent",
    "fork-agent",
    "clone-agent",
    "approvals",
    "route",
    "leader-role",
    "profile",
    "install-skill",
    "node",
    "inbox",
];
/// M4 maintenance command: in the catalog and its own help, hidden from root help.
const MACHINE: &[&str] = &["wait", "attach-app-server-leader", "coordinator"];
const JARGON: &[&str] = &[
    "fully-qualified",
    "fully qualified",
    "logical recipient",
    "logical to",
    "logical target",
    "persist message",
    "persisted message",
    "harness",
    "stable-qualified",
    "qualified name",
    "case_id",
    "result_received",
    "provider.worker.spawn_argv",
];

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, at: &Path, map: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                map.insert(key, None);
                visit(root, &path, map);
            } else {
                map.insert(key, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut map = BTreeMap::new();
    visit(root, root, &mut map);
    map
}
fn canary_path(env: &HermeticTestEnv) -> String {
    let bin = env.root().join("native-canaries");
    fs::create_dir(&bin).unwrap();
    let log = env.root().join("native-called");
    for tool in [
        "pi",
        "codex",
        "claude",
        "copilot",
        "grok",
        "agent",
        "cursor",
        "gh",
        "tmux",
        "ssh",
        "kiro-cli",
        "kiro-cli-chat",
    ] {
        let path = bin.join(tool);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' native >> '{}'\nexit 77\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}
fn words(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|s| !s.is_empty())
        .collect()
}
fn no_jargon(text: &str) {
    let lower = text.to_lowercase();
    let found = JARGON
        .iter()
        .filter(|word| lower.contains(**word))
        .collect::<Vec<_>>();
    assert!(
        found.is_empty(),
        "H3 author-generated Human jargon leaked {found:?}:\n{text}"
    );
}
fn examples(help: &str, command: &str) -> Vec<Vec<String>> {
    let command = match command { "add-agent" | "start-agent" => "start", other => other };
    let mut in_examples = false;
    let mut found = Vec::new();
    for line in help.lines() {
        let lower = line.to_lowercase();
        if lower.contains("下一步") || lower.contains("next action") {
            break;
        }
        if lower.contains("示例")
            || lower.contains("例子")
            || lower.contains("examples")
            || lower.contains("怎么用")
        {
            in_examples = true;
        }
        if !in_examples {
            continue;
        }
        let line = line.trim().trim_start_matches("$ ").trim_matches('`');
        if let Some(rest) = line.strip_prefix("team-agent ") {
            let argv = shell_words(rest);
            if argv.first().map(String::as_str) == Some(command) {
                found.push(argv);
            }
        }
    }
    found
}
// Only quote/escape splitting: never execute a shell, expand credentials, or run substitutions.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut escape = false;
    let mut active = false;
    for c in line.chars() {
        if escape {
            token.push(c);
            escape = false;
            active = true;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escape = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                token.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
            active = true;
        } else if c == '#' {
            break;
        } else if c.is_whitespace() {
            if active {
                words.push(std::mem::take(&mut token));
                active = false;
            }
        } else {
            token.push(c);
            active = true;
        }
    }
    assert!(
        quote.is_none() && !escape,
        "invalid quoting in actual help example: {line}"
    );
    if active {
        words.push(token);
    }
    words
}
fn help_property(command: &str) {
    let env = HermeticTestEnv::enter(command);
    let cwd = env.workspace("help");
    let path = canary_path(&env);
    fs::write(
        env.home().join(".team-agent/argv-routing.json"),
        "{invalid route config",
    )
    .unwrap();
    let before = snapshot(env.root());
    let references = Regex::new(r"team-agent\s+([a-z][a-z-]*)").unwrap();
    for flag in ["-h", "--help"] {
        let out = env.run_cli_env(
            &cwd,
            &[command, flag],
            &[("PATH", &path), ("TEAM_AGENT_CLI_ARGV_ROUTING", "on")],
        );
        let help = text(&out);
        assert_eq!(
            snapshot(env.root()),
            before,
            "H5 help wrote files or invoked native: {command} {flag}: {help}"
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "H4 help exit: {command}: {help}"
        );
        no_jargon(&help);
        assert!(
            !help.trim().is_empty(),
            "H4/H5 empty launcher help: {command} {flag}"
        );
        for reference in references.captures_iter(&help) {
            assert!(
                !MACHINE.contains(&&reference[1]) && !RETIRED.contains(&&reference[1]),
                "H1 private or retired command tutorial leaked: {help}"
            );
        }
    }
}
fn examples_property(command: &str) {
    let env = HermeticTestEnv::enter(command);
    let cwd = env.workspace("examples");
    let _path = env.with_env("PATH", "/usr/bin:/bin");
    let path = canary_path(&env);
    fs::create_dir(cwd.join("agents")).unwrap();
    fs::write(cwd.join("agents/reviewer.md"), "---\nname: reviewer\nrole: assistant\nprovider: pi\nmodel: openai-codex/gpt-6-luna\nauth_mode: subscription\ndangerously_skip_permissions: false\n---\nReview changes.\n").unwrap();
    if matches!(command, "start" | "team" | "add-agent" | "start-agent") {
        // The new dry-run creation example needs a real source, not a fake
        // missing-path exception to the strict Phase0 parser contract.
        fs::write(
            cwd.join("TEAM.md"),
            "---\nname: canonical-example\nprovider: pi\n---\nControlled documentation example.\n",
        )
        .unwrap();
    }
    let help = text(&env.run_cli(&cwd, &[command, "--help"]));
    let examples = examples(&help, command);
    assert!(
        !examples.is_empty(),
        "H4 examples missing for {command}:\n{help}"
    );
    let functional = examples
        .iter()
        .filter(|argv| {
            !argv
                .iter()
                .skip(1)
                .take_while(|arg| arg.as_str() != "--")
                .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
        })
        .count();
    let launcher = matches!(command, "pi" | "codex" | "claude" | "copilot" | "grok");
    let minimum = if launcher && command != "pi" { 1 } else { 2 };
    assert!(
        functional >= minimum,
        "H4 too few real non-help examples for {command}: {help}"
    );
    if launcher {
        assert!(
            examples
                .iter()
                .any(|argv| argv.len() == 1 && argv[0] == command),
            "H4 launcher must include its actual bare startup example: {help}"
        );
    }
    for mut argv in examples {
        for word in &mut argv {
            *word = word
                .replace("$SKILL_DIR", cwd.to_str().unwrap())
                .replace("${SKILL_DIR}", cwd.to_str().unwrap())
                .replace("$PANE", "%999999")
                .replace("${PANE}", "%999999");
        }
        // Explicit workspace selection now requires an existing directory. Supply
        // the advertised example's workspace while leaving missing role resources
        // to the normal command-level refusal below.
        for pair in argv.windows(2) {
            if pair[0] == "--workspace" && pair[1] != "." {
                fs::create_dir_all(cwd.join(&pair[1])).unwrap();
            }
        }
        // Execute the printed argv WITHOUT adding --help; missing fixture resources may
        // safely refuse with exit1, but a parser/required-argument refusal (2) is not an example.
        // A heredoc is shell syntax: its printed body is stdin, not an argument.
        let stdin = argv.iter().position(|word| word.starts_with("<<")).map(|at| {
            let end = argv.remove(at)[2..].to_string();
            let body: Vec<&str> = help.lines().skip_while(|line| !line.contains("<<"))
                .skip(1).take_while(|line| *line != end).collect();
            body.join("\n") + "\n"
        });
        let mut run = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        run.args(&argv).current_dir(&cwd);
        env.configure_command(&mut run);
        run.env("PATH", &path).env("TEAM_AGENT_CLI_ARGV_ROUTING", "off");
        if let Some(body) = stdin {
            let file = env.root().join("heredoc");
            fs::write(&file, body).unwrap();
            run.stdin(fs::File::open(file).unwrap());
        }
        let out = run.output().unwrap();
        assert_ne!(
            out.status.code(),
            Some(2),
            "H4 advertised example rejected by actual parser: {argv:?}: {}",
            text(&out)
        );
        assert!(
            !text(&out).contains("invalid choice") && !text(&out).contains("unknown option"),
            "H4 invalid example: {argv:?}: {}",
            text(&out)
        );
    }
}


#[test]
#[serial(env)]
fn root_guidance_uses_canonical_start_and_does_not_expose_private_commands() {
    let env = HermeticTestEnv::enter("root-guidance");
    let cwd = env.workspace("root");
    let help = text(&env.run_cli(&cwd, &["--help"]));
    for step in ["team-agent start", "send worker", "inbox leader", "doctor", "--workspace", "--team"] {
        assert!(help.contains(step), "missing {step}: {help}");
    }
    let references = Regex::new(r"team-agent\s+([a-z][a-z-]*)").unwrap();
    for reference in references.captures_iter(&help) {
        assert!(!MACHINE.contains(&&reference[1]) && !RETIRED.contains(&&reference[1]), "{help}");
    }
    no_jargon(&help);
}
#[test]
#[serial(env)]
fn h1_unknown_suggestions_and_full_user_index_never_offer_machine_commands() {
    let env = HermeticTestEnv::enter("suggestions");
    let cwd = env.workspace("empty");
    for typo in [
        "resultz",
        "wair",
        "identit",
        "watc",
        "sessionz",
        "validat",
        "prefligh",
        "wait-readz",
        "e2x",
        "pee",
        "coordinato",
        "attach-app-server-leade",
    ] {
        let out = env.run_cli(&cwd, &[typo]);
        let help = text(&out);
        let tokens = words(&help);
        assert_eq!(
            out.status.code(),
            Some(1),
            "unknown command legacy exit preserved: {help}"
        );
        let leaks = MACHINE
            .iter()
            .chain(RETIRED)
            .filter(|name| tokens.contains(**name))
            .collect::<Vec<_>>();
        assert!(
            leaks.is_empty(),
            "H1 private suggestion/index leaks for {typo}: {leaks:?}\n{help}"
        );
    }
}
#[test]
#[serial(env)]
fn h3_all_actual_help_outputs_are_free_of_author_jargon() {
    let env = HermeticTestEnv::enter("jargon-all");
    let cwd = env.workspace("empty");
    let mut all = text(&env.run_cli(&cwd, &["--help"]));
    for command in HUMAN {
        all.push_str(&text(&env.run_cli(&cwd, &[command, "--help"])));
    }
    no_jargon(&all);
}
fn hidden_help(command: &str) {
    let env = HermeticTestEnv::enter(command);
    let cwd = env.workspace("hidden");
    let path = canary_path(&env);
    let before = snapshot(env.root());
    for flag in ["-h", "--help"] {
        let out = env.run_cli_env(&cwd, &[command, flag], &[("PATH", &path)]);
        let help = text(&out);
        assert_eq!(
            snapshot(env.root()),
            before,
            "H2 hidden help executed business/wrote files: {help}"
        );
        assert_eq!(
            out.status.code(),
            Some(2),
            "H2 hidden help must be generic Usage exit2: {command} {flag}: {help}"
        );
        assert!(
            help.contains("team-agent --help"),
            "H2 no generic Human navigation: {help}"
        );
        assert!(
            !words(&help).contains(command),
            "H2 private name leaked: {help}"
        );
        for flag in [
            "--task",
            "--case",
            "--socket",
            "--thread-id",
            "--providers",
            "--allow-raw-screen",
            "--once",
            "--workspace",
            "--team",
            "--json",
        ] {
            assert!(
                !help.contains(flag),
                "H2 private usage/flags leaked {flag}: {help}"
            );
        }
    }
}
macro_rules! human_properties {
    ($($id:ident => $command:literal),+ $(,)?) => {$ (
        mod $id {
            use super::*;
            #[test] #[serial(env)] fn help_is_pure_on_bad_route() { help_property($command); }
            #[test] #[serial(env)] fn printed_examples_reach_actual_parser_without_help_shortcut() { examples_property($command); }
        }
    )+};
}
human_properties! {
    start => "start", stop => "stop", team => "team", agent => "agent",
    send => "send", status => "status", models => "models",
    restart => "restart", stop_agent => "stop-agent",
    doctor => "doctor", approvals => "approvals", leaders => "leaders",
    route => "route", leader_prompt => "leader-role", profile => "profile", install_skill => "install-skill",
    node => "node",
    claim_leader => "claim-leader",
    pi => "pi", codex => "codex", claude => "claude", copilot => "copilot", grok => "grok", kiro => "kiro", inbox => "inbox",
}

/// A retired verb is an alias or a refusal; its help and usage guidance name the
/// canonical successor and never send the user back to the retired verb itself.
fn retired_alias(command: &str) {
    let env = HermeticTestEnv::enter(command);
    let cwd = env.workspace("empty");
    let before = snapshot(env.root());
    for args in [vec![command, "--help"], vec![command, "--no-such-option"]] {
        let out = env.run_cli(&cwd, &args);
        let output = text(&out);
        if command == "coordinator" {
            assert_eq!(out.status.code(), Some(2), "{args:?}: {output}");
            assert!(
                output.contains("retired") && output.contains("team-agent schedule"),
                "{args:?} must explain coordinator retirement and its successor: {output}"
            );
        }
        assert!(!output.contains(&format!("team-agent {command} ")) && !output.contains(&format!("team-agent {command}\n")),
            "{args:?} sends the user back to the retired verb:\n{output}");
        assert!(output.contains("team-agent "), "{args:?} names no canonical command:\n{output}");
    }
    assert_eq!(snapshot(env.root()), before, "retired help had effects: {command}");
}
macro_rules! retired_alias_properties {
    ($($id:ident => $command:literal),+ $(,)?) => {$ (
        #[test] #[serial(env)] fn $id() { retired_alias($command); }
    )+};
}
retired_alias_properties! {
    retired_quick_start => "quick-start", retired_add_agent => "add-agent",
    retired_start_agent => "start-agent", retired_reset_agent => "reset-agent",
    retired_clone_agent => "clone-agent", retired_fork_agent => "fork-agent", retired_remove_agent => "remove-agent",
    retired_takeover => "takeover", retired_attach_leader => "attach-leader",
    retired_coordinator => "coordinator", retired_shutdown => "shutdown",
}
/// Maintainer order 2026-12-03 removed `team-agent shutdown`. The name is refused
/// before argument parsing or workspace access (exit 2), names `team-agent stop`, and
/// leaves an existing team's state, logs and every other file byte-identical.
#[test]
#[serial(env)]
fn retired_shutdown_refuses_before_touching_a_live_team() {
    const REFUSAL: &str =
        "'shutdown' is retired; use team-agent stop [--workspace WORKSPACE] [--team TEAM]";
    let env = HermeticTestEnv::enter("retired-shutdown");
    let cwd = env.workspace("live-team");
    let path = canary_path(&env);
    fs::create_dir_all(cwd.join(".team/runtime")).unwrap();
    fs::create_dir_all(cwd.join(".team/logs")).unwrap();
    let row = r#"{"status":"running","pane_id":"%1","window_name":"worker"}"#;
    fs::write(
        cwd.join(".team/runtime/state.json"),
        format!(
            r#"{{"status":"alive","active_team_key":"t","team_key":"t","session_name":"team-t","agents":{{"worker":{row}}},"teams":{{"t":{{"team_key":"t","status":"alive","session_name":"team-t","agents":{{"worker":{row}}}}}}}}}"#
        ),
    )
    .unwrap();
    fs::write(cwd.join(".team/logs/events.jsonl"), "{\"event\":\"fixture\"}\n").unwrap();
    let ws = cwd.to_str().unwrap().to_string();
    let before = snapshot(env.root());
    for argv in [
        vec!["shutdown"],
        vec!["shutdown", "--help"],
        vec!["shutdown", "-h"],
        vec!["shutdown", "--keep-logs"],
        vec!["shutdown", "--workspace", ws.as_str(), "--team", "t"],
        vec!["shutdown", "--workspace", ws.as_str(), "--team", "t", "--keep-logs", "--json"],
        vec!["shutdown", "--json"],
    ] {
        let out = env.run_cli_env(&cwd, &argv, &[("PATH", &path)]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{argv:?} must exit 2: stdout={stdout} stderr={stderr}");
        if argv.contains(&"--json") {
            let value: serde_json::Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|_| panic!("{argv:?} --json refusal must be JSON: stdout={stdout} stderr={stderr}"));
            assert_eq!(value["ok"], serde_json::Value::Bool(false), "{argv:?}: {value}");
            assert!(
                value["error"].as_str().is_some_and(|error| error.contains(REFUSAL)),
                "{argv:?} must name team-agent stop: {value}"
            );
        } else {
            assert!(stdout.is_empty(), "{argv:?} printed on stdout: {stdout}");
            assert!(
                stderr.lines().next().is_some_and(|line| line.ends_with(REFUSAL)),
                "{argv:?} must refuse on stderr with the retired-name line: {stderr}"
            );
        }
        assert!(
            !format!("{stdout}{stderr}").contains("team-agent shutdown"),
            "{argv:?} sends the user back to the retired verb: {stdout}{stderr}"
        );
        assert_eq!(
            snapshot(env.root()),
            before,
            "{argv:?} touched the workspace, its team state/logs, HOME or a native tool: {stdout}{stderr}"
        );
    }
}
macro_rules! hidden_properties {
    ($($id:ident => $command:literal),+ $(,)?) => {$ (
        #[test] #[serial(env)] fn $id() { hidden_help($command); }
    )+};
}
hidden_properties! {
    h2_wait => "wait", h2_attach_app_server_leader => "attach-app-server-leader",
}

#[test]
#[serial(env)]
fn restart_refuses_unreadable_state_before_any_effect() {
    let env = HermeticTestEnv::enter("restart-unreadable");
    let ws = env.workspace("roster");
    fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    fs::write(ws.join(".team/runtime/state.json"), "{broken").unwrap();
    let path = canary_path(&env);
    let before = snapshot(env.root());
    let out = env.run_cli_env(&ws, &["restart", "worker", "--team", "example", "--json"], &[("PATH", &path)]);
    assert!(!out.status.success(), "restart must refuse unreadable state");
    let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["phase"], "planning_or_selection");
    assert_eq!(snapshot(env.root()), before, "refusal must not change files or run a native tool");
}

// Retired commands reject all argv forms even with a valid legacy spec and
// unreadable runtime state, without workspace/native-tool side effects.
fn retired_unknown(command: &str) {
    let env = HermeticTestEnv::enter(command);
    let cwd = env.workspace("retired");
    let path = canary_path(&env);
    fs::write(
        cwd.join("TEAM.md"),
        "---\nname: retired-demo\nobjective: Retired command fixture.\nprovider: pi\nmodel: openai-codex/gpt-6-luna\n---\nFixture team.\n",
    )
    .unwrap();
    fs::create_dir(cwd.join("agents")).unwrap();
    fs::write(cwd.join("agents/worker.md"), "---\nname: worker\nrole: assistant\nprovider: pi\nmodel: openai-codex/gpt-6-luna\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\nReply to leader.\n").unwrap();
    let compiled = team_agent::compiler::compile_team(&cwd).expect("valid retired-command fixture");
    team_agent::model::spec::validate_spec(&compiled, &cwd).expect("valid legacy spec");
    fs::write(
        cwd.join("team.spec.yaml"),
        team_agent::model::yaml::dumps(&compiled),
    )
    .unwrap();
    fs::create_dir_all(cwd.join(".team/runtime")).unwrap();
    fs::write(cwd.join(".team/runtime/state.json"), "{unreadable state").unwrap();
    let ws = cwd.to_str().unwrap().to_string();
    let spec = cwd.join("team.spec.yaml").to_str().unwrap().to_string();
    let mut forms: Vec<Vec<&str>> = vec![
        vec![],
        vec!["--json"],
        vec!["--help"],
        vec!["-h"],
        vec!["--workspace", ws.as_str(), "--team", "t", "--json"],
    ];
    forms.push(match command {
        "e2e" => vec!["--providers", "fake", "--real"],
        "allow-peer-talk" => vec!["alpha", "bravo", "--team", "t"],
        "results" => vec!["--case", "c", "--team", "t"],
        "validate" | "preflight" => vec![ws.as_str()],
        "peek" => vec![
            "worker",
            "--allow-raw-screen",
            "--head",
            "2",
            "--tail",
            "5",
            "--search",
            "needle",
        ],
        "wait-ready" => vec!["--timeout", "0"],
        _ => vec!["--team", "t"],
    });
    if command == "validate" {
        forms.push(vec![spec.as_str()]);
    }
    let before = snapshot(env.root());
    for form in forms {
        let mut argv = vec![command];
        argv.extend(form);
        let out = env.run_cli_env(&cwd, &argv, &[("PATH", &path)]);
        let output = text(&out);
        assert_eq!(out.status.code(), Some(1), "retired {argv:?}: {output}");
        assert!(
            out.stdout.is_empty(),
            "retired {argv:?} printed output: {output}"
        );
        assert!(
            output.contains(&format!("Unknown command: '{command}'")),
            "retired {argv:?} must use the generic unknown-command refusal: {output}"
        );
        assert!(output.contains("team-agent --help"), "{output}");
        assert!(
            !output.contains(&format!("team-agent {command}")),
            "retired usage leaked: {output}"
        );
        let tokens = words(&output);
        let leaks = MACHINE
            .iter()
            .chain(RETIRED.iter().filter(|name| **name != command))
            .filter(|name| tokens.contains(**name))
            .collect::<Vec<_>>();
        assert!(
            leaks.is_empty(),
            "retired {argv:?} suggested {leaks:?}: {output}"
        );
        assert_eq!(
            snapshot(env.root()),
            before,
            "retired {argv:?} changed files or invoked a native tool: {output}"
        );
    }
    let typo = format!("{command}x");
    let out = env.run_cli_env(&cwd, &[&typo], &[("PATH", &path)]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!text(&out).contains(&format!("team-agent {command}")));
    assert_eq!(snapshot(env.root()), before, "retired typo changed fixture");
}

macro_rules! retired_properties {
    ($($id:ident => $command:literal),+ $(,)?) => {$ (
        #[test] #[serial(env)] fn $id() { retired_unknown($command); }
    )+};
}
retired_properties! {
    retired_cursor_launcher => "cursor",
    r289_e2e => "e2e", r289_allow_peer_talk => "allow-peer-talk", r289_results => "results",
    r289_validate => "validate", r289_identity => "identity", r289_sessions => "sessions",
    r289_watch => "watch", r289_peek => "peek", r289_wait_ready => "wait-ready", r289_preflight => "preflight",
}


#[test]
#[serial(env)]
fn quick_start_source_alias_and_team_id_share_the_canonical_read_only_plan() {
    let env = HermeticTestEnv::enter("quick-start-alias");
    let cwd = env.workspace("calling");
    let workspace = env.workspace("runtime");
    let source = cwd.join("roles");
    fs::create_dir_all(source.join("agents")).unwrap();
    fs::write(source.join("TEAM.md"), "---\nname: alias-team\nprovider: pi\n---\nAlias source.\n").unwrap();
    fs::write(source.join("agents/worker.md"), "---\nname: worker\nrole: assistant\nprovider: pi\nmodel: openai-codex/gpt-6-luna\nauth_mode: subscription\ndangerously_skip_permissions: false\n---\nReply to the leader.\n").unwrap();
    let path = canary_path(&env);
    let before = snapshot(env.root());
    let mut args = vec!["start", "--from", "roles", "--team", "named"];
    args.extend(["--workspace", workspace.to_str().unwrap(), "--dry-run", "--json"]);
    let out = env.run_cli_env(&cwd, &args, &[("PATH", &path)]);
    assert!(out.status.success(), "{}", text(&out));
    let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(receipt["steps"].as_array().is_some_and(|steps| !steps.is_empty()), "{receipt}");
    assert_eq!(snapshot(env.root()), before, "dry-run changed its source, workspace, or native canaries");

    // D1: the `quick-start` source alias is retired. The same alias argv is refused
    // before any effect and names the canonical `start --from` successor.
    let mut args = vec!["quick-start", "roles", "--team-id", "named", "--detail"];
    args.extend(["--workspace", workspace.to_str().unwrap(), "--dry-run", "--json"]);
    let out = env.run_cli_env(&cwd, &args, &[("PATH", &path)]);
    assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
    assert!(text(&out).contains("team-agent start --from"), "{}", text(&out));
    assert_eq!(snapshot(env.root()), before, "retired quick-start alias had effects: {args:?}");
}

#[test]
#[serial(env)]
fn unified_start_aliases_are_read_only_equivalent_plans() {
    let env = HermeticTestEnv::enter("start-aliases");
    let cwd = env.workspace("empty");
    let path = canary_path(&env);
    let before = snapshot(env.root());
    let mut expected = None;
    for prefix in [
        vec!["start"], vec!["add-agent"], vec!["start-agent"], vec!["agent", "add"], vec!["agent", "start"],
    ] {
        let mut args = prefix;
        args.extend(["reviewer", "--provider", "pi", "--model", "openai-codex/gpt-6-luna", "--role", "Code reviewer", "--dry-run", "--json"]);
        let out = env.run_cli_env(&cwd, &args, &[("PATH", &path)]);
        assert!(out.status.success(), "{}", text(&out));
        let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(receipt["steps"].as_array().is_some_and(|steps| !steps.is_empty()), "{receipt}");
        if let Some(steps) = &expected { assert_eq!(&receipt["steps"], steps); }
        else { expected = Some(receipt["steps"].clone()); }
        assert_eq!(snapshot(env.root()), before, "dry-run wrote files or invoked native code");
    }
}

#[test]
#[serial(env)]
fn retired_prompt_is_a_usage_error_before_workspace_or_native_effects() {
    let env = HermeticTestEnv::enter("retired-role-option");
    let cwd = env.workspace("empty");
    let path = canary_path(&env);
    let before = snapshot(env.root());
    for prefix in [
        &["start", "worker"][..],
        &["agent", "start", "worker"],
        &["agent", "add", "worker"],
        &["start-agent", "worker"],
        &["add-agent", "worker"],
        &["team", "start"],
    ] {
        for tail in [
            &["--prompt=ROLE_SENTINEL", "--dry-run", "--json"][..],
            &["--prompt", "ROLE_SENTINEL"],
            &["--role", "Reviewer", "--prompt=ROLE_SENTINEL", "--json"],
            &["--prompt"],
            &["--help", "--prompt", "ROLE_SENTINEL"],
            &["--prompt", "ROLE_SENTINEL", "--help"],
            &["--workspace", "missing", "--prompt", "ROLE_SENTINEL"],
        ] {
            let args = [prefix, tail].concat();
            let out = env.run_cli_env(&cwd, &args, &[("PATH", &path)]);
            assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
            if tail.contains(&"--json") {
                let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(result["ok"], false);
                assert_eq!(result["log"], "");
            } else {
                assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
            }
            let message = text(&out);
            assert!(
                words(&message).contains("--role")
                    && message.contains("team-agent send")
                    && !message.contains("ROLE_SENTINEL"),
                "{args:?}: {message}"
            );
            assert_eq!(snapshot(env.root()), before, "{args:?} had effects");
        }
    }
}

#[test]
#[serial(env)]
fn role_syntax_errors_refuse_instead_of_sending_or_writing() {
    let env = HermeticTestEnv::enter("role-syntax");
    let cwd = env.workspace("empty");
    let path = canary_path(&env);
    let before = snapshot(env.root());
    for (args, problem) in [
        (
            &["start", "worker", "--role"][..],
            "Provide the required argument: value for --role.",
        ),
        (
            &["start", "worker", "--role=  "],
            "invalid value for --role",
        ),
        (
            &["start", "worker", "--role", "one", "--role=two"],
            "duplicate option: --role",
        ),
        (
            &["start", "worker", "one", "--role=two"],
            "trailing role text",
        ),
        (
            &["team", "start", "--role", "one"],
            "team start does not apply per-agent role patches",
        ),
        (
            &["agent", "restart", "worker", "--role=one"],
            "unknown option",
        ),
    ] {
        let out = env.run_cli_env(&cwd, args, &[("PATH", &path)]);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
        assert!(
            text(&out).contains(problem) && !text(&out).contains("--prompt"),
            "{out:?}"
        );
        assert_eq!(snapshot(env.root()), before, "{args:?} had effects");
    }
}

#[test]
#[serial(env)]
fn retired_start_overrides_refuse_before_effects_with_canonical_guidance() {
    let env = HermeticTestEnv::enter("retired-start-overrides");
    let cwd = env.workspace("empty");
    let path = canary_path(&env);
    let before = snapshot(env.root());
    for args in [
        vec!["quick-start", ".", "--yes", "--json"],
        vec!["quick-start", ".", "--name", "old-name", "--json"],
        vec!["quick-start", ".", "--backend", "tmux", "--json"],
        vec!["quick-start", ".", "--backend=conpty", "--json"],
        vec!["add-agent", "worker", "--force", "--json"],
        vec!["start-agent", "worker", "--force", "--json"],
        vec!["start", "worker", "--session", "fresh", "--allow-fresh", "--json"],
    ] {
        let out = env.run_cli_env(&cwd, &args, &[("PATH", &path)]);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("team-agent start"), "{}", text(&out));
        assert_eq!(snapshot(env.root()), before, "retired input had effects: {args:?}");
    }
}


#[test]
#[serial(env)]
fn doctor_help_points_to_public_doctor_command() {
    let env = HermeticTestEnv::enter("doctor-help");
    let cwd = env.workspace("empty");
    let output = env.run_cli(&cwd, &["doctor", "--help"]);
    let text = text(&output);
    assert!(output.status.success(), "doctor --help: {text}");
    assert!(
        text.contains("Usage: team-agent doctor")
            && text.contains("Examples:")
            && text.contains("Next Action:"),
        "{text}"
    );
    assert!(
        !text.chars().any(|ch| matches!(ch, '\u{3400}'..='\u{9fff}')),
        "doctor help must retain English guidance: {text}"
    );
}

#[test]
fn r289_retired_names_have_no_catalog_record() {
    for command in RETIRED {
        assert!(catalog::COMMAND_SPECS
            .iter()
            .all(|spec| spec.name != *command));
    }
}
