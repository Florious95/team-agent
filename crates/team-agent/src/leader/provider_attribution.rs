//!
//! Positive provider attribution for leader panes.

use std::collections::BTreeMap;
use std::process::Command;

use crate::provider::Provider;
use crate::transport::PaneInfo;

use super::helpers::{parse_provider, provider_wire};

// Command grammar, not provider identity parsing: these are process argv/current-command
// needles observed in tmux panes.
const COMMAND_GRAMMAR_PROVIDER_COMMANDS: &[(&str, Provider)] = &[
    ("claude", Provider::ClaudeCode),
    ("claude.exe", Provider::ClaudeCode),
    ("codex", Provider::Codex),
    ("copilot", Provider::Copilot),
    ("gemini", Provider::GeminiCli),
    ("grok", Provider::Grok),
    ("fake", Provider::Fake),
    ("pi", Provider::Pi),
    ("pi.exe", Provider::Pi),
];

/// Leader-only fallback for a live tmux pane whose CLI has no native adapter
/// (any external agent CLI). It selects the input dialect only: buffered paste,
/// a short floor, one Enter. It is exactly what `TEAM_AGENT_LEADER_PROVIDER=claude`
/// parses to, and is never evidence for worker spawn, session capture or resume.
/// The real command stays in the receiver's `pane_current_command`.
pub(crate) const GENERIC_LEADER_PROVIDER: Provider = Provider::Claude;

pub(crate) fn attribute_pane_provider(pane: &PaneInfo) -> Option<Provider> {
    attribute_pane_provider_with_process(pane, provider_from_pid_env, provider_from_pid_argv)
}

fn attribute_pane_provider_with_process<FEnv, FArg>(
    pane: &PaneInfo,
    provider_from_env_pid: FEnv,
    provider_from_argv_pid: FArg,
) -> Option<Provider>
where
    FEnv: Fn(u32) -> Option<Provider>,
    FArg: Fn(u32) -> Option<Provider>,
{
    provider_from_env(&pane.leader_env)
        .or_else(|| pane.pane_pid.and_then(|pid| provider_from_env_pid(pid)))
        .or_else(|| {
            pane.current_command
                .as_deref()
                .and_then(attribute_command_provider)
        })
        .or_else(|| pane.pane_pid.and_then(|pid| provider_from_argv_pid(pid)))
        .or_else(|| {
            pane.pane_pid
                .and_then(|pid| provider_from_process_tree_argv(pid, &provider_from_argv_pid))
        })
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


fn provider_from_env(env: &BTreeMap<String, String>) -> Option<Provider> {
    env.get("TEAM_AGENT_LEADER_PROVIDER")
        .filter(|raw| !raw.is_empty())
        .and_then(|raw| parse_provider(raw))
}

fn provider_from_pid_argv(pid: u32) -> Option<Provider> {
    process_command_line(pid)
        .as_deref()
        .and_then(provider_from_command_text)
}

fn provider_from_process_tree_argv(
    root_pid: u32,
    provider_from_argv_pid: &impl Fn(u32) -> Option<Provider>,
) -> Option<Provider> {
    crate::platform::process_table::ProcessTable::parent_tree(root_pid)
        .ok()?
        .into_iter()
        .filter(|pid| *pid != root_pid)
        .find_map(provider_from_argv_pid)
}

fn provider_from_pid_env(pid: u32) -> Option<Provider> {
    process_environment(pid)
        .as_deref()
        .and_then(provider_from_env_text)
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

fn provider_from_env_text(text: &str) -> Option<Provider> {
    text.split(|ch: char| ch == '\0' || ch.is_ascii_whitespace())
        .find_map(|part| part.strip_prefix("TEAM_AGENT_LEADER_PROVIDER="))
        .filter(|raw| !raw.is_empty())
        .and_then(parse_provider)
}

pub(crate) fn provider_matches(candidate: Provider, expected: Provider) -> bool {
    candidate == expected
        || matches!(
            (candidate, expected),
            (Provider::Claude, Provider::ClaudeCode) | (Provider::ClaudeCode, Provider::Claude)
        )
}


// 0.5.x Windows portability Batch 4: process command-line + environ
// probes route through `crate::platform::argv`. Unix keeps
// byte-preserving semantics (Linux `/proc/<pid>/cmdline` + `environ`;
// other Unix `ps -p ... -o command=`; macOS environ is `None` because
// the pre-batch code also returned `None` on non-Linux). Windows
// returns `None` per design §Batch 4 conservative anchor (unknown
// argv must never infer elevated approval).
//
// The command-line format expected by the caller is a
// whitespace-joined single string, so we join the argv tokens after
// the platform probe. On the non-Linux Unix `ps` fallback path the
// tokens come already whitespace-split from `ps -o command=`; joining
// them back with spaces reproduces the exact pre-batch shape.
fn process_command_line(pid: u32) -> Option<String> {
    let argv = crate::platform::argv::argv_tokens(pid)?;
    if argv.is_empty() {
        return None;
    }
    Some(argv.join(" "))
}

fn process_environment(pid: u32) -> Option<String> {
    crate::platform::argv::environ_text(pid)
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
            leader_env: BTreeMap::new(),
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
    fn pane_env_provider_wins_over_command() {
        let mut pane = pane("codex", None);
        pane.leader_env.insert(
            "TEAM_AGENT_LEADER_PROVIDER".to_string(),
            "copilot".to_string(),
        );

        assert_eq!(attribute_pane_provider(&pane), Some(Provider::Copilot));
    }

    #[test]
    fn node_form_copilot_is_attributed_from_process_argv() {
        let pane = pane("node", Some(4242));

        assert_eq!(
            attribute_pane_provider_with_process(
                &pane,
                |_| None,
                |pid| (pid == 4242).then_some(Provider::Copilot),
            ),
            Some(Provider::Copilot)
        );
    }

    #[test]
    fn process_env_provider_wins_for_node_form() {
        let pane = pane("node /opt/homebrew/bin/copilot", Some(4242));

        assert_eq!(
            attribute_pane_provider_with_process(
                &pane,
                |pid| (pid == 4242).then_some(Provider::Copilot),
                |_| Some(Provider::Codex),
            ),
            Some(Provider::Copilot)
        );
    }
}
