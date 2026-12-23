//! Preserve operator settings across the tmux boundary, never caller credentials.
use std::collections::BTreeMap;
use std::path::Path;

use crate::provider::Provider;

#[cfg(unix)]
pub(crate) use team_agent_contract::host::command::framework_identity;

#[cfg(not(unix))]
pub(crate) fn framework_identity(key: &str) -> bool {
    key.starts_with("TEAM_AGENT_CALLER_")
        || key.starts_with("TEAM_AGENT_LEADER_")
        || key.starts_with("TEAM_AGENT_MCP_AUTO_APPROVE")
        || matches!(
            key,
            "TEAM_AGENT_MACHINE_FINGERPRINT"
                | "TEAM_AGENT_TEAM_ID"
                | "TEAM_AGENT_OWNER_TEAM_ID"
                | "TEAM_AGENT_ID"
                | "TEAM_AGENT_AGENT_ID"
                | "TEAM_AGENT_WORKSPACE"
                | "TEAM_AGENT_MCP_LEADER_UUID"
                | "TEAM_AGENT_AUTH_MODE"
        )
}

pub(crate) fn scrub_command(command: &mut std::process::Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(framework_identity) {
            command.env_remove(key);
        }
    }
}

const WORKER_IDENTITY_EXACT: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_EFFORT",
    "CODEX_THREAD_ID",
    crate::pi_args::RELAY_ENV,
    "PI_SESSION_FILE",
    "PI_SESSION_ID",
    "PI_MODEL",
];

/// The public launch context never becomes part of the exported environment.
pub fn worker_spawn_env<I>(
    parent_env: I,
    _workspace: &Path,
    _agent_id: &str,
    _team_id: Option<&str>,
    _auth_mode: Option<&str>,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    parent_env
        .into_iter()
        .filter(|(key, _)| {
            is_posix_shell_identifier(key)
                && !is_worker_identity_key(key)
                && !matches!(
                    key.as_str(),
                    "COPILOT_DISABLE_TERMINAL_TITLE" | "TMUX" | "TMUX_PANE"
                )
        })
        .collect()
}

pub(crate) fn isolate_worker_spawn_env(
    target_provider: Provider,
    env: &mut BTreeMap<String, String>,
    base_env_unset: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut env_unset = base_env_unset
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();

    if target_provider != Provider::Pi {
        // A tmux server can retain these even when the caller overlay is empty.
        for key in [
            "PI_CODING_AGENT",
            "PI_CODING_AGENT_DIR",
            "PI_PROVIDER",
            "PI_FFF_MODE",
            "PI_REASONING_LEVEL",
        ] {
            env_unset.insert(key.to_owned());
        }
    }
    if target_provider != Provider::Copilot {
        env_unset.insert("COPILOT_DISABLE_TERMINAL_TITLE".into());
    }
    env_unset.extend(WORKER_IDENTITY_EXACT.iter().copied().map(str::to_owned));
    // worker_spawn_env has already discarded inherited identity values. Keep
    // their names in the unset plan so a reused server cannot restore them.
    env_unset.extend(
        std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .chain(env.keys().cloned())
            .filter(|key| {
                is_posix_shell_identifier(key)
                    && (is_worker_identity_key(key)
                        || (target_provider != Provider::Pi && key.starts_with("PI_")))
            }),
    );
    env.retain(|key, _| !env_unset.contains(key));
    env_unset.into_iter().collect()
}

fn is_worker_identity_key(key: &str) -> bool {
    framework_identity(key)
        || key.starts_with("CLAUDE_CODE_")
        || WORKER_IDENTITY_EXACT.contains(&key)
}

fn is_posix_shell_identifier(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}


#[cfg(test)]
mod tests {
    use super::*;


    fn make_parent_env(extras: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut env = vec![
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("HOME".to_string(), "/Users/test".to_string()),
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("CLAUDE_API_KEY".to_string(), "sk-test".to_string()),
            ("OPENAI_API_KEY".to_string(), "sk-test".to_string()),
            ("COPILOT_TOKEN".to_string(), "tok".to_string()),
            // Leader identity — must be stripped.
            (
                "TEAM_AGENT_LEADER_PROVIDER".to_string(),
                "claude".to_string(),
            ),
            (
                "TEAM_AGENT_LEADER_SESSION_UUID".to_string(),
                "leader-uuid".to_string(),
            ),
            (
                "TEAM_AGENT_MACHINE_FINGERPRINT".to_string(),
                "fp".to_string(),
            ),
            ("TEAM_AGENT_TEAM_ID".to_string(), "alpha".to_string()),
            ("TEAM_AGENT_LEADER_BYPASS".to_string(), "1".to_string()),
            (
                "COPILOT_DISABLE_TERMINAL_TITLE".to_string(),
                "1".to_string(),
            ),
            // Random noise — non-whitelisted prefix.
            ("RANDOM_NOISE".to_string(), "x".to_string()),
            ("TMUX".to_string(), "leader-pane".to_string()),
            ("TMUX_PANE".to_string(), "%0".to_string()),
        ];
        for (k, v) in extras {
            env.push((k.to_string(), v.to_string()));
        }
        env
    }

    #[test]
    fn worker_spawn_env_strips_leader_identity_keys() {
        let env = worker_spawn_env(
            make_parent_env(&[]),
            Path::new("/ws"),
            "developer",
            Some("alpha"),
            None,
        );
        for stripped in [
            "TEAM_AGENT_LEADER_PROVIDER",
            "TEAM_AGENT_LEADER_SESSION_UUID",
            "TEAM_AGENT_MACHINE_FINGERPRINT",
            "TEAM_AGENT_TEAM_ID",
            "TEAM_AGENT_LEADER_BYPASS",
            "COPILOT_DISABLE_TERMINAL_TITLE",
            "TMUX",
            "TMUX_PANE",
        ] {
            assert!(
                !env.contains_key(stripped),
                "worker env must not contain leader identity key `{stripped}`; env={env:?}"
            );
        }
    }


    #[test]
    fn worker_spawn_env_inherits_parent_env_minus_strip_list() {
        let env = worker_spawn_env(
            make_parent_env(&[]),
            Path::new("/ws"),
            "developer",
            None,
            None,
        );
        // Inherit-then-strip: every parent key passes through EXCEPT the
        // strip list. PATH-like + provider creds + random user vars all
        // present.
        assert!(env.contains_key("PATH"));
        assert!(env.contains_key("HOME"));
        assert!(env.contains_key("TERM"));
        assert!(env.contains_key("CLAUDE_API_KEY"));
        assert!(env.contains_key("OPENAI_API_KEY"));
        // Random user env (e.g. NODE_EXTRA_CA_CERTS, TA_SPAWN_ENV_CANARY)
        // MUST pass through — this was the worker_spawn_env_red contract
        // that the pre-final whitelist approach broke.
        assert!(
            env.contains_key("RANDOM_NOISE"),
            "0.3.28 final: worker env inherits parent — random user vars \
             must pass through (NODE_EXTRA_CA_CERTS / TA_SPAWN_ENV_CANARY \
             contract). Got env={env:?}"
        );
    }

    #[test]
    fn worker_spawn_env_drops_posix_invalid_keys() {
        let parent = make_parent_env(&[("CARGO_BIN_EXE_team-agent", "/bin/x")]);
        let env = worker_spawn_env(parent, Path::new("/ws"), "developer", None, None);
        assert!(!env.contains_key("CARGO_BIN_EXE_team-agent"));
    }

    #[test]
    fn worker_spawn_env_strips_inherited_caller_context() {
        let parent = make_parent_env(&[
            ("TEAM_AGENT_CALLER_PROVIDER", "claude"),
            ("TEAM_AGENT_CALLER_PANE_ID", "%1"),
            ("TEAM_AGENT_CALLER_TMUX_ENDPOINT", "/tmp/old-tmux.sock"),
        ]);
        let env = worker_spawn_env(parent, Path::new("/ws"), "developer", None, None);
        assert!(!env.keys().any(|key| key.starts_with("TEAM_AGENT_CALLER_")));
    }
}
