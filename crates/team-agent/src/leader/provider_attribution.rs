//!
//! Positive provider attribution for leader panes.

use crate::provider::Provider;
use crate::transport::PaneInfo;

// Command grammar, not provider identity parsing: these are process argv/current-command
// needles observed in tmux panes.
const COMMAND_GRAMMAR_PROVIDER_COMMANDS: &[(&str, Provider)] = &[
    ("claude", Provider::ClaudeCode),
    ("claude.exe", Provider::ClaudeCode),
    ("codex", Provider::Codex),
    ("copilot", Provider::Copilot),
    ("gemini", Provider::GeminiCli),
    ("grok", Provider::Grok),
    ("agy", Provider::Agy),
    ("antigravity", Provider::Agy),
    ("fake", Provider::Fake),
    ("pi", Provider::Pi),
    ("pi.exe", Provider::Pi),
];

/// Leader-only fallback for a live tmux pane whose CLI has no native adapter
/// (any external agent CLI). It selects the input dialect only: buffered paste,
/// a short floor, one Enter. Never evidence for worker capture or resume.
/// The real command stays in the receiver's `pane_current_command`.
pub(crate) const GENERIC_LEADER_PROVIDER: Provider = Provider::Claude;

pub(crate) fn attribute_pane_provider(pane: &PaneInfo) -> Option<Provider> {
    pane.current_command.as_deref().and_then(attribute_command_provider)
        .or_else(|| pane.pane_pid.and_then(provider_from_pid_argv))
        .or_else(|| pane.pane_pid.and_then(|pid| provider_from_process_tree_argv(pid, &provider_from_pid_argv)))
}

pub(crate) fn attribute_command_provider(command: &str) -> Option<Provider> {
    provider_from_command_text(command)
}

pub(crate) fn attribute_argv_provider(argv: &[String]) -> Option<Provider> {
    let (exe, args) = argv.split_first()?;
    let operand = args.first().map(String::as_str);
    if matches!(exe.rsplit('/').next()?, "sh" | "bash" | "dash" | "ksh" | "zsh") {
        // A shebang launch exposes the interpreter as argv[0]. Only the script
        // operand identifies the wrapper; never interpret shell -c text or later args.
        let script = operand.filter(|arg| !arg.starts_with('-'))?;
        return provider_from_command_name(script.rsplit('/').next()?);
    }
    provider_from_entrypoint(exe, operand)
}

pub(crate) fn command_matches_provider(provider: Provider, command: &str) -> bool {
    attribute_command_provider(command)
        .is_some_and(|candidate| provider_matches(candidate, provider))
}

fn provider_from_pid_argv(pid: u32) -> Option<Provider> {
    process_command_line(pid)
        .as_deref()
        .and_then(provider_from_command_text)
}

pub(super) fn wrapper_has_agy(root: u32) -> bool {
    provider_from_process_tree_argv(root, &|_| None) == Some(Provider::Agy)
}

fn provider_from_process_tree_argv(
    root_pid: u32,
    provider_from_argv_pid: &impl Fn(u32) -> Option<Provider>,
) -> Option<Provider> {
    use crate::platform::process_table::{ProcessTable, TableQuery};

    let table = ProcessTable::sample_query(TableQuery::Parents);
    let children = table.descendants_sorted(root_pid);
    if children.iter().any(|&pid| {
        pid != root_pid
            && team_agent_contract::host::process::process_executable_path(pid).is_ok_and(|image| {
                agy_descendant(root_pid, pid, &image, |child| {
                    table
                        .iter()
                        .find(|row| row.pid == child)
                        .map(|row| row.ppid)
                })
            })
    }) {
        return Some(Provider::Agy);
    }
    children
        .into_iter()
        .filter(|pid| *pid != root_pid)
        .filter_map(provider_from_argv_pid)
        .find(|provider| *provider != Provider::Agy)
}

/// A wrapper's arguments aren't proof of a native Antigravity process.
pub(crate) fn agy_descendant(
    root: u32,
    pid: u32,
    image: &std::path::Path,
    parent: impl Fn(u32) -> Option<u32>,
) -> bool {
    if pid == root || image.file_name().is_none_or(|name| name != "antigravity") {
        return false;
    }
    let mut ancestor = pid;
    for _ in 0..3 {
        let Some(next) = parent(ancestor) else {
            break;
        };
        if next == root {
            return true;
        }
        ancestor = next;
    }
    false
}

fn provider_from_command_text(text: &str) -> Option<Provider> {
    let mut words = text.split_whitespace();
    provider_from_entrypoint(words.next()?, words.next())
}

fn provider_from_command_name(name: &str) -> Option<Provider> {
    COMMAND_GRAMMAR_PROVIDER_COMMANDS.iter().find_map(|(cmd, provider)| (*cmd == name).then_some(*provider))
}

fn provider_from_entrypoint(executable: &str, operand: Option<&str>) -> Option<Provider> {
    let normalize = |word: &str| word.trim_matches(['\'', '"']).to_ascii_lowercase().replace('\\', "/");
    let executable = normalize(executable);
    let name = executable.rsplit('/').next()?;
    let agy_image = matches!(name, "agy" | "antigravity");
    let interpreted = matches!(name, "node" | "node.exe" | "bun" | "bun.exe" | "python" | "python3")
        || name.starts_with("python3.");
    // A shell's argv contains PATH assignments and quoted scripts; neither is
    // executable identity. Inspect its real children instead. For interpreters,
    // only the script operand (never prompts or later arguments) is evidence.
    let entrypoint = if interpreted {
        let script = normalize(operand?);
        if script.starts_with('-') { return None; }
        script
    } else { executable };
    let basename = entrypoint.rsplit('/').next()?;
    let basename = [".js", ".mjs", ".cjs", ".py"].into_iter()
        .find_map(|suffix| basename.strip_suffix(suffix)).unwrap_or(basename);
    if let Some(provider) = provider_from_command_name(basename) {
        if provider == Provider::Agy && !agy_image {
            return None;
        }
        return Some(provider);
    }
    if !interpreted { return None; }
    // Public npm entrypoints whose file is named cli.js/index.js, rather than
    // the command. This examines observed argv; it never probes install paths.
    let (_, package) = entrypoint.rsplit_once("/node_modules/")?;
    [
        ("@anthropic-ai/claude-code/", Provider::ClaudeCode),
        ("@openai/codex/", Provider::Codex),
        ("@github/copilot/", Provider::Copilot),
        ("@google/gemini-cli/", Provider::GeminiCli),
        ("@earendil-works/pi-coding-agent/", Provider::Pi),
        ("@mariozechner/pi-coding-agent/", Provider::Pi),
    ].into_iter().find_map(|(prefix, provider)| package.starts_with(prefix).then_some(provider))
}



pub(crate) fn provider_matches(candidate: Provider, expected: Provider) -> bool {
    candidate == expected
        || matches!(
            (candidate, expected),
            (Provider::Claude, Provider::ClaudeCode) | (Provider::ClaudeCode, Provider::Claude)
        )
}

fn process_command_line(pid: u32) -> Option<String> {
    let argv = crate::platform::argv::argv_tokens(pid)?;
    if argv.is_empty() {
        return None;
    }
    Some(argv.join(" "))
}



#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{PaneId, SessionName};
    fn pane(command: &str, pid: Option<u32>) -> PaneInfo {
        PaneInfo {
            pane_id: PaneId::new("%1"),
            session: SessionName::new("team-test"),
            window_index: None,
            window_name: None,
            pane_index: None,
            tty: None,
            current_command: Some(command.to_string()),
            current_path: None,
            active: true,
            pane_pid: pid,
            leader_env: Default::default(),
        }
    }

    #[test]
    fn exact_pi_command_is_attributed_without_substring_guessing() {
        assert_eq!(attribute_command_provider("pi"), Some(Provider::Pi));
        assert_eq!(
            attribute_command_provider("/opt/homebrew/bin/pi --model openai/gpt-5"),
            Some(Provider::Pi)
        );
        assert_eq!(attribute_command_provider("pilot"), None);
    }

    #[test]
    fn shell_path_and_prompt_mentions_are_not_provider_identity() {
        assert_eq!(attribute_command_provider("sh -lc PATH=/home/user/.claude/proxy/bin TEAM_AGENT_LEADER_PROVIDER=codex codex"), None);
        assert_eq!(attribute_command_provider("codex --prompt 'ask claude and copilot'"), Some(Provider::Codex));
        assert_eq!(attribute_command_provider("python3.14 /private/claude-fixture/bin/codex --prompt claude"), Some(Provider::Codex));
        assert_eq!(attribute_command_provider("node /tmp/not-a-provider.js --prompt claude"), None);
        assert_eq!(attribute_command_provider("python3 -c 'claude'"), None);
        assert_eq!(attribute_command_provider("node /public/node_modules/@anthropic-ai/claude-code/cli.js --prompt codex"), Some(Provider::ClaudeCode));
    }

    #[test]
    fn direct_command_form_recognizes_copilot() {
        assert_eq!(
            attribute_pane_provider(&pane("copilot --allow-all-tools", None)),
            Some(Provider::Copilot)
        );
    }

    #[test]
    fn node_running_non_provider_stays_none() {
        assert_eq!(attribute_pane_provider(&pane("node", None)), None);
        assert_eq!(
            attribute_command_provider("node /tmp/not-a-provider.js"),
            None
        );
    }

    #[test]
    fn stale_pane_environment_cannot_override_command() {
        let mut pane = pane("codex", None);
        pane.leader_env.insert(
            "TEAM_AGENT_LEADER_PROVIDER".to_string(),
            "copilot".to_string(),
        );

        assert_eq!(attribute_pane_provider(&pane), Some(Provider::Codex));
    }

    #[test]
    fn attributed_wrapper_command_uses_its_argv_not_a_pane_variable() {
        let mut pane = pane("node /opt/homebrew/bin/copilot", None);
        pane.leader_env
            .insert("TEAM_AGENT_LEADER_PROVIDER".into(), "pi".to_string());
        assert_eq!(attribute_pane_provider(&pane), Some(Provider::Copilot));
    }
}
