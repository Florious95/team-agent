//! Public lifecycle guidance follows the intuitive surface without changing bridges.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

const LEGACY: &[&str] = &[
    "quick-start",
    "shutdown",
    "leader-prompt",
    "add-agent",
    "start-agent",
    "stop-agent",
    "remove-agent",
    "reset-agent",
    "clone-agent",
    "fork-agent",
];
const REFERENCES: &[&str] = &[
    "references/team-agent-operator.md",
    "references/team-in-team.md",
    "references/recovery-runbook.md",
    "references/bug-as-artifact-flow.md",
];
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}
fn skill() -> PathBuf {
    repo().join("skills/team-agent")
}
fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}
struct Case {
    env: HermeticTestEnv,
    root: PathBuf,
}
impl Case {
    fn new() -> Self {
        let env = HermeticTestEnv::enter("phase2-public-docs");
        env.assert_no_real_tmux();
        let root = env.workspace("docs");
        env.assert_path_under_root(&root);
        Self { env, root }
    }
    fn run(&self, args: &[&str]) -> Output {
        self.env
            .run_cli_env(&self.root, args, &[("TEAM_AGENT_CLI_ARGV_ROUTING", "off")])
    }
}
fn inventory(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    collect(root, root, &mut out);
    out
}

#[test]
#[serial_test::serial(env)]
fn actual_help_keeps_new_and_legacy_commands_discoverable_without_effects() {
    let case = Case::new();
    let before = inventory(&case.root);
    let root = case.run(&["--help"]);
    assert!(root.status.success());
    let root = String::from_utf8(root.stdout).unwrap();
    // 34d41fc7: root help lists only the canonical lifecycle forms; legacy
    // verbs are hidden compatibility commands that stay discoverable through
    // their own --help (which must still be complete and effect-free).
    for command in ["start", "stop", "restart", "team", "agent"]
        .into_iter()
        .chain(LEGACY.iter().copied())
    {
        let listed = root.lines()
            .any(|line| line.split_whitespace().next() == Some(command));
        assert_eq!(listed, !LEGACY.contains(&command), "root help listing of {command}: {root}");
        let output = case.run(&[command, "--help"]);
        // D1 (0.6.0) retired quick-start; shutdown was removed by maintainer order
        // (2026-12-03). Neither is a hidden compatibility verb: every form, `--help`
        // included, is refused with exit 2 and no effects, naming the successor.
        let retired = match command {
            "quick-start" => Some("team-agent start --from"),
            "shutdown" => Some("team-agent stop"),
            "leader-prompt" => Some("team-agent leader-role"),
            _ => None,
        };
        if let Some(successor) = retired {
            assert_eq!(output.status.code(), Some(2), "{command}: {output:?}");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                text.contains(successor) && !text.contains(&format!("team-agent {command}")),
                "{command} --help must name {successor} and never the retired verb: {text}"
            );
            continue;
        }
        assert!(output.status.success(), "{command}: {output:?}");
        let help = String::from_utf8(output.stdout).unwrap();
        for section in [
            "Purpose:",
            "Usage:",
            "Options:",
            "Examples:",
            "Next Action:",
        ] {
            assert!(help.contains(section), "{command} missing {section}");
        }
    }
    assert_eq!(inventory(&case.root), before);
}

#[test]
fn every_legacy_lifecycle_help_redirects_only_to_current_daily_forms() {
    // D1 (0.6.0) retired quick-start and the 2026-12-03 maintainer order removed
    // shutdown, so neither has an alias row here. LEGACY still lists both, so no
    // next action may name them.
    for (legacy, preferred) in [
        ("add-agent", "team-agent start"),
        ("start-agent", "team-agent start"),
        ("stop-agent", "team-agent stop"),
        ("remove-agent", "team-agent agent remove"),
        ("reset-agent", "team-agent agent reset"),
        ("clone-agent", "team-agent agent clone"),
        ("fork-agent", "team-agent agent fork"),
    ] {
        let help = team_agent::cli::emit::__test_command_help(Some(legacy));
        // 1d2d4d5a: add-agent/start-agent are canonical start aliases whose
        // help is the start help itself; other legacy verbs keep a marked
        // compatibility bridge.
        let alias = matches!(legacy, "add-agent" | "start-agent");
        if alias {
            assert_eq!(help, team_agent::cli::emit::__test_command_help(Some("start")), "{legacy}");
        } else {
            assert!(help.contains("Compatibility"), "unmarked bridge: {legacy}");
        }
        let next = help.split_once("Next Action:\n").unwrap().1;
        assert!(alias || next.contains(preferred), "{legacy}: {next}");
        for old in LEGACY {
            assert!(
                !next.contains(&format!("team-agent {old}")),
                "old next action: {legacy}: {next}"
            );
        }
    }
}

#[test]
fn restart_help_states_the_two_defaults_and_context_loss_boundary() {
    let help = team_agent::cli::emit::__test_command_help(Some("restart"));
    for phrase in [
        "default to --session auto",
        "keeps preserve",
        "--dry-run",
        "not guaranteed saved memory",
        "leaves explicitly stopped seats alone",
        "partial/unknown",
    ] {
        assert!(help.contains(phrase), "missing {phrase}: {help}");
    }
    assert!(!help.to_ascii_lowercase().contains("paused"), "restart help still names the removed paused state: {help}");
}

#[test]
#[serial_test::serial(env)]
fn role_help_separates_launch_from_task_dispatch() {
    let case = Case::new();
    let before = inventory(&case.root);
    for cmd in [
        "",
        "start",
        "agent",
        "team",
        "send",
        "leader-role",
        "start-agent",
        "add-agent",
    ] {
        let out = if cmd.is_empty() {
            case.run(&["--help"])
        } else {
            case.run(&[cmd, "--help"])
        };
        assert!(out.status.success(), "{cmd}: {out:?}");
        let help = String::from_utf8(out.stdout).unwrap();
        assert!(
            !help.contains("--prompt") && !help.contains("team-agent leader-prompt"),
            "{cmd}: {help}"
        );
        assert!(
            help.contains("team-agent send") && help.contains("task"),
            "{cmd}: {help}"
        );
        if matches!(cmd, "start" | "agent" | "start-agent" | "add-agent") {
            assert!(
                help.contains("--role ROLE_DEFINITION")
                    && help.contains("--role-file")
                    && help.contains("trailing"),
                "{cmd}: {help}"
            );
        }
        if matches!(cmd, "" | "start" | "agent") {
            let examples: Vec<_> = help.lines().collect();
            let pair = examples.iter().enumerate().any(|(i, line)| {
                let Some((_, args)) = line.split_once("start ") else {
                    return false;
                };
                let Some(seat) = args.split_whitespace().next() else {
                    return false;
                };
                args.contains("--role ")
                    && examples[i + 1..]
                        .iter()
                        .any(|next| next.contains(&format!("team-agent send {seat} ")))
            });
            assert!(
                pair,
                "{cmd} needs separate role and task examples for one agent: {help}"
            );
        }
    }
    assert_eq!(inventory(&case.root), before);
}

#[test]
fn public_role_recipes_use_the_new_flag_and_a_separate_send() {
    let handbook = read(&repo().join("docs/reference/team-agent-operator.md"));
    let coverage: Value =
        serde_json::from_str(&read(&skill().join("command-coverage.json"))).unwrap();
    let mut role_commands = 0;
    for entry in coverage["commands"].as_array().unwrap() {
        let command = entry["command"].as_str().unwrap();
        assert!(
            !command.contains("--prompt") && !command.starts_with("team-agent leader-prompt"),
            "{command}"
        );
        if command.starts_with("team-agent start ") && command.contains("--role ") {
            assert!(handbook.contains(command), "{command}");
            role_commands += 1;
        }
    }
    assert!(
        role_commands > 0,
        "no inline role example in command coverage"
    );
    for path in [
        skill().join("SKILL.md"),
        repo().join("docs/reference/team-agent-operator.md"),
        repo().join("README.md"),
        repo().join("README.zh.md"),
    ] {
        let doc = read(&path);
        let mut demonstrated = false;
        for line in doc.lines().map(str::trim) {
            if let Some(args) = line.strip_prefix("team-agent start ") {
                assert!(!args.contains("--prompt"), "{}: {line}", path.display());
                if args.contains("--role ") {
                    let seat = args.split_whitespace().next().unwrap();
                    assert!(
                        doc.contains(&format!("team-agent send {seat} ")),
                        "{}: {line}",
                        path.display()
                    );
                    demonstrated = true;
                }
            }
        }
        assert!(demonstrated, "{}: no inline role example", path.display());
    }
}

#[test]
#[serial_test::serial(env)]
fn role_release_matches_the_cli_installer_and_all_platforms() {
    let version = env!("CARGO_PKG_VERSION");
    let series = (
        env!("CARGO_PKG_VERSION_MAJOR").parse::<u64>().unwrap(),
        env!("CARGO_PKG_VERSION_MINOR").parse::<u64>().unwrap(),
    );
    assert!(
        series >= (0, 7),
        "the incompatible role CLI must not ship as {version}"
    );
    let output = Case::new().run(&["--version"]);
    assert!(output.status.success() && output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("team-agent {version}\n")
    );
    let package: Value = serde_json::from_str(&read(&repo().join("package.json"))).unwrap();
    assert_eq!(package["version"], version);
    assert_eq!(
        package["optionalDependencies"].as_object().unwrap().len(),
        3
    );
    for name in ["cli-darwin-arm64", "cli-darwin-x64", "cli-linux-x64"] {
        let path = repo()
            .join("npm/platform-packages")
            .join(name)
            .join("package.json");
        let platform: Value = serde_json::from_str(&read(&path)).unwrap();
        let id = format!("@team-agent/{name}");
        assert_eq!(platform["name"], id);
        assert_eq!(platform["version"], version);
        assert_eq!(package["optionalDependencies"][&id], version);
    }
    let workflow = read(&repo().join(".github/workflows/publish-npm.yml"));
    assert!(
        workflow.contains(&format!("version: \"{version}\",")),
        "publish version differs from {version}"
    );
}

#[test]
fn current_public_guides_have_no_legacy_shell_recipe() {
    let mut paths = vec![
        skill().join("SKILL.md"),
        repo().join("README.md"),
        repo().join("README.zh.md"),
    ];
    paths.extend(REFERENCES.iter().map(|name| skill().join(name)));
    paths.push(repo().join("docs/reference/team-agent-operator.md"));
    paths.push(skill().join("docs/reference/team-agent-operator.md"));
    for path in paths {
        let text = read(&path);
        let mut shell = false;
        for line in text.lines() {
            if let Some(language) = line.trim().strip_prefix("```") {
                shell = matches!(language, "sh" | "bash" | "shell");
                continue;
            }
            if shell {
                let mut words = line.split_whitespace();
                if words.next() == Some("team-agent") {
                    let verb = words.next().unwrap_or("");
                    assert!(
                        !LEGACY.contains(&verb),
                        "obsolete recipe in {}: {line}",
                        path.display()
                    );
                }
            }
        }
    }
}

#[test]
fn skill_and_references_preserve_choices_scope_and_recovery_guards() {
    let core = read(&skill().join("SKILL.md"));
    for phrase in [
        "name: team-agent",
        "team-agent start --from",
        "team-agent stop",
        "team-agent team restart",
        "--session preserve",
        "provider",
        "bypass",
        "in-team short name",
        "<workspace>::<team>/<agent>",
        "report_result",
        "Compatibility bridges",
        "version string",
    ] {
        assert!(core.contains(phrase), "missing {phrase}");
    }
    let recovery = read(&skill().join("references/recovery-runbook.md"));
    for phrase in [
        "--session preserve",
        "payload handoff",
        "L1",
        "L2",
        "L3",
        "residuals.owned_files",
        "recovery.context_reset",
    ] {
        assert!(recovery.contains(phrase), "missing {phrase}");
    }
    let nested = read(&skill().join("references/team-in-team.md"));
    for phrase in [
        "--workspace \"$CHILD_WORKSPACE\"",
        "--team \"$CHILD_TEAM\"",
        "parent",
        "do not spoof",
        "two-hop",
    ] {
        assert!(nested.contains(phrase), "missing {phrase}");
    }
}

#[test]
fn local_skill_links_resolve_inside_the_packaged_single_source() {
    let mut paths = vec![skill().join("SKILL.md")];
    paths.extend(REFERENCES.iter().map(|name| skill().join(name)));
    for path in paths {
        for segment in read(&path).split("](").skip(1) {
            let link = segment
                .split(')')
                .next()
                .unwrap()
                .split('#')
                .next()
                .unwrap();
            if link.is_empty() || link.starts_with("https://") {
                continue;
            }
            let target = path.parent().unwrap().join(link).canonicalize().unwrap();
            assert!(
                target.starts_with(skill()) && target.is_file(),
                "bad link: {link}"
            );
        }
    }
    let package: Value = serde_json::from_str(&read(&repo().join("package.json"))).unwrap();
    assert!(package["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "skills"));
    assert!(read(&repo().join("npm/install.mjs"))
        .contains("[\"install-skill\", \"--target\", \"all\", \"--source\", source, \"--json\"]"));
}

#[test]
#[serial_test::serial(env)]
fn send_input_sources_are_public_in_help_skill_and_command_inventory() {
    let output = Case::new().run(&["send", "--help"]);
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    let compact = read(&skill().join("SKILL.md"));
    let handbook = read(&repo().join("docs/reference/team-agent-operator.md"));
    let coverage: Value =
        serde_json::from_str(&read(&skill().join("command-coverage.json"))).unwrap();
    for flag in ["--file", "--stdin"] {
        assert!(help.contains(flag), "send --help omits {flag}");
        assert!(
            compact
                .split("\n## ")
                .any(|section| section.contains("send") && section.contains(flag)),
            "the skill omits send {flag}"
        );
        assert!(
            coverage["commands"].as_array().unwrap().iter().any(|entry| {
                let command = entry["command"].as_str().unwrap();
                command.starts_with("team-agent send ")
                    && command
                        .split_whitespace()
                        .take_while(|t| *t != "--")
                        .any(|t| t == flag)
                    && handbook.contains(command)
            }),
            "the handbook and coverage inventory need a common send {flag} example"
        );
    }
    assert!(!handbook.contains("or message-file source is added"));
}

#[test]
#[serial_test::serial(env)]
fn node_commands_are_public_in_help_skill_and_command_inventory() {
    let case = Case::new();
    let root = String::from_utf8(case.run(&["--help"]).stdout).unwrap();
    let row = "node          Register SSH hosts to run Team Agent commands on";
    assert!(root.lines().any(|line| line.trim() == row), "root help must list: {row}\n{root}");
    let help = case.run(&["node", "--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8(help.stdout).unwrap();
    let compact = read(&skill().join("SKILL.md"));
    let handbook = read(&repo().join("docs/reference/team-agent-operator.md"));
    let coverage: Value =
        serde_json::from_str(&read(&skill().join("command-coverage.json"))).unwrap();
    let commands: Vec<&str> = coverage["commands"].as_array().unwrap().iter()
        .map(|entry| entry["command"].as_str().unwrap()).collect();
    for form in ["team-agent node add ", "team-agent node list", "team-agent node remove "] {
        assert!(help.contains(form), "node --help omits {form}");
        assert!(
            commands.iter().any(|command| command.starts_with(form) && handbook.contains(command)),
            "the handbook and coverage inventory need a common {form} example"
        );
    }
    assert!(compact.contains("team-agent node add ") && compact.contains("--node "), "the skill must show how to use a node");
    assert!(
        commands.iter().any(|command| command.contains(" --node ") && handbook.contains(command)),
        "the handbook and coverage inventory need a common --node example"
    );
    assert!(!root.contains("__node-exec") && !help.contains("__node-exec"), "the remote entry is not for people");
}

#[test]
fn existing_handbook_mirrors_and_new_coverage_promises_are_synchronized() {
    let canonical = fs::read(repo().join("docs/reference/team-agent-operator.md")).unwrap();
    assert!(
        !fs::symlink_metadata(skill().join("docs/reference/team-agent-operator.md"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "npm excludes symlinks: the existing packaged mirror must be materialized"
    );
    for mirror in [
        "docs/reference/team-agent-operator.md",
        "references/team-agent-operator.md",
    ] {
        assert_eq!(fs::read(skill().join(mirror)).unwrap(), canonical);
    }
    let coverage: Value =
        serde_json::from_str(&read(&skill().join("command-coverage.json"))).unwrap();
    assert_eq!(
        coverage["authority"]["compact_skill_smoke"]["policy"],
        "all_compact_commands_are_subset_only"
    );
    for command in [
        "team-agent start --from .team/current --workspace . --team project-team",
        "team-agent stop --workspace . --team project-team --json",
        "team-agent team restart --workspace . --team project-team --json",
        "team-agent start reviewer --workspace . --team project-team",
    ] {
        let entries: Vec<_> = coverage["commands"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["command"] == command)
            .collect();
        assert_eq!(entries.len(), 1, "missing or duplicate: {command}");
        assert_eq!(entries[0]["bucket"], "declared_gap");
        assert_eq!(entries[0]["covered"], false);
    }
}

#[test]
#[serial_test::serial(env)]
fn actual_install_skill_copies_core_and_all_references_to_private_home() {
    let case = Case::new();
    let source = skill();
    let result = case.run(&[
        "install-skill",
        "--target",
        "all",
        "--source",
        source.to_str().unwrap(),
        "--json",
    ]);
    assert!(result.status.success(), "{result:?}");
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    let installed = value["installed"].as_array().unwrap();
    assert_eq!(installed.len(), 3);
    let mut files = vec!["SKILL.md"];
    files.extend_from_slice(REFERENCES);
    files.extend([
        "docs/reference/team-agent-operator.md",
        "command-coverage.json",
    ]);
    for target in installed {
        let dest = Path::new(target["dest"].as_str().unwrap());
        assert!(dest.starts_with(case.env.home()), "not isolated: {target}");
        assert_eq!(target["dry_run"], false);
        for file in &files {
            assert_eq!(
                fs::read(dest.join(file)).unwrap(),
                fs::read(source.join(file)).unwrap(),
                "copy mismatch: {file}"
            );
        }
    }
}

#[test]
#[serial_test::serial(env)]
fn documented_creation_forms_are_readonly_plans_not_native_spawns() {
    let case = Case::new();
    let source = case.root.join(".team/current");
    fs::create_dir_all(source.join("agents")).unwrap();
    fs::write(
        source.join("TEAM.md"),
        "---\nname: project-team\n---\nBounded documentation example.\n",
    )
    .unwrap();
    fs::write(
        source.join("agents/reviewer.md"),
        "---\nprovider: pi\ndangerously_skip_permissions: false\n---\nReview the change.\n",
    )
    .unwrap();
    let before = inventory(&case.root);
    for args in [
        vec![
            "start",
            "--from",
            ".team/current",
            "--workspace",
            ".",
            "--team",
            "project-team",
            "--dry-run",
            "--json",
        ],
        vec![
            "team",
            "start",
            ".team/current",
            "--workspace",
            ".",
            "--team",
            "project-team",
            "--dry-run",
            "--json",
        ],
    ] {
        let result = case.run(&args);
        assert!(result.status.success(), "{result:?}");
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["scope"]["team"], "project-team");
        assert_eq!(value["steps"][0]["action"], "quick_start");
        assert_eq!(inventory(&case.root), before);
    }
}
