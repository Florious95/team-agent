use std::collections::BTreeSet;
use std::ffi::OsStr;

use super::{HostError, HostErrorKind};
use crate::contract::plan::LaunchPlan;

/// Byte-preserving POSIX single quoting. This is not JSON/YAML or a provider argv builder.
/// The legacy helper is private/provider-coupled; no old module is imported or changed.
pub fn quote(value: &OsStr) -> Result<Vec<u8>, HostError> {
    let bytes = value.as_encoded_bytes();
    if bytes.contains(&0) {
        return Err(HostError::new("shell NUL", HostErrorKind::Invalid));
    }
    let mut output = Vec::with_capacity(bytes.len() + 2);
    output.push(b'\'');
    for byte in bytes {
        if *byte == b'\'' {
            output.extend_from_slice(b"'\\''");
        } else {
            output.push(*byte);
        }
    }
    output.push(b'\'');
    Ok(output)
}

/// The owned tmux pane execs the native program: pane_pid becomes the real native PID.
/// remain-on-exit is set in the private server's config before spawn; the tmux server,
/// not screen text or a second shell, owns wait/exit facts. Dead panes never take input.
pub fn launch_script(
    plan: &LaunchPlan,
    inherited_identity_keys: &BTreeSet<String>,
) -> Result<Vec<u8>, HostError> {
    launch_with_relay(plan, inherited_identity_keys, None)
}

/// Structured seats exec the supervisor; the host separately verifies its child.
pub(crate) fn launch_with_relay(
    plan: &LaunchPlan,
    inherited_identity_keys: &BTreeSet<String>,
    relay: Option<(&std::path::Path, &std::path::Path)>,
) -> Result<Vec<u8>, HostError> {
    plan.environment
        .validate()
        .map_err(|_| HostError::new("launch environment", HostErrorKind::Invalid))?;
    let mut script = b"#!/bin/sh\numask 077\ncd ".to_vec();
    script.extend(quote(plan.cwd.as_os_str())?);
    script.extend_from_slice(b" || exit 126\n");
    if inherited_identity_keys
        .iter()
        .any(|key| !crate::contract::types::valid_env_key(key))
    {
        return Err(HostError::new(
            "inherited identity key",
            HostErrorKind::Invalid,
        ));
    }
    // A borrowed tmux server can contain identity keys absent from the caller.
    // Unset names in the child only. No borrowed server or session is modified.
    let pi = if plan.launcher.command == "pi" {
        "PI_SESSION_FILE|PI_SESSION_ID|PI_MODEL"
    } else {
        "PI_*"
    };
    script.extend_from_slice(format!(r#"[ -x /usr/bin/env ] && [ -x /usr/bin/sed ] || exit 126
TEAM_AGENT_HOST_NAMES=$(/usr/bin/env | /usr/bin/sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p') || exit 126
for TEAM_AGENT_HOST_KEY in $TEAM_AGENT_HOST_NAMES; do
    case "$TEAM_AGENT_HOST_KEY" in
        TEAM_AGENT_*|CLAUDECODE|CLAUDE_EFFORT|CLAUDE_CODE_*|CODEX_THREAD_ID|{pi}) unset "$TEAM_AGENT_HOST_KEY" || exit 126;;
    esac
done
unset TEAM_AGENT_HOST_NAMES TEAM_AGENT_HOST_KEY
"#).as_bytes());
    // Clear inherited framework identities first; only the explicit captured overlay wins.
    for key in plan.environment.remove.union(inherited_identity_keys) {
        script.extend_from_slice(b"unset ");
        script.extend_from_slice(key.as_bytes());
        script.push(b'\n');
    }
    for (key, value) in &plan.environment.set {
        if super::command::framework_identity(key) {
            continue;
        }
        script.extend_from_slice(b"export ");
        script.extend_from_slice(key.as_bytes());
        script.push(b'=');
        script.extend(quote(value)?);
        script.push(b'\n');
    }

    // Exec the public command by bare name, exactly as the user's shell would:
    // `sh` resolves it through PATH, so wrappers on PATH run and keep their name.
    plan.launcher
        .validate()
        .map_err(|_| HostError::new("public launch command", HostErrorKind::Invalid))?;
    script.extend_from_slice(b"export PATH=");
    script.extend(quote(&plan.launcher.search_path)?);
    script.extend_from_slice(b"\nexec ");
    if let Some((candidate, directory)) = relay {
        script.extend(quote(candidate.as_os_str())?);
        script.extend_from_slice(b" __codex-worker ");
        script.extend(quote(directory.as_os_str())?);
        script.push(b' ');
    }
    script.extend(quote(std::ffi::OsStr::new(&plan.launcher.command))?);
    for argument in &plan.arguments {
        script.push(b' ');
        script.extend(quote(argument)?);
    }
    script.push(b'\n');
    Ok(script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::plan::{CarrierReport, CarrierUse, EnvironmentDelta, ExpectedSession, LaunchEntrypoint};
    use crate::contract::types::Digest;

    #[test]
    fn worker_launch_keeps_the_actual_terminal_without_exporting_an_identity() {
        let plan = LaunchPlan {
            executable: "/usr/bin/env".into(),
            launcher: LaunchEntrypoint {
                command: "env".into(), search_path: "/usr/bin:/bin".into(),
                executable: "/usr/bin/env".into(), sha256: Digest([0; 32]),
            },
            arguments: vec![], executable_inputs: vec![], cwd: "/".into(),
            environment: EnvironmentDelta { remove: Default::default(), set: Default::default() },
            expected_session: ExpectedSession::CaptureAfterLaunch, materialization: vec![],
            carriers: CarrierReport { model: CarrierUse::NotRequested, prompt: CarrierUse::NotRequested,
                mcp: CarrierUse::NotRequested, bypass: CarrierUse::NotRequested, effort: CarrierUse::NotRequested },
        };
        for inherited in [
            BTreeSet::new(),
            BTreeSet::from(["TEAM_AGENT_OWNER_TEAM_ID".to_string()]),
        ] {
            let script = launch_script(&plan, &inherited).unwrap();
            let result = std::process::Command::new("/bin/sh")
                .arg("-c").arg(String::from_utf8(script).unwrap()).env_clear()
                .env("TMUX_PANE", "%7").env("TMUX", "/tmp/owned.sock,1,0")
                .env("TEAM_AGENT_OWNER_TEAM_ID", "foreign")
                .env("TEAM_AGENT_CALLER_PANE_ID", "%99")
                .env("TEAM_AGENT_UNRELATED", "stale").output().unwrap();
            assert!(result.status.success());
            let output = String::from_utf8(result.stdout).unwrap();
            assert!(!output.contains("foreign") && !output.contains("%99") && !output.contains("TEAM_AGENT_UNRELATED"));
            assert!(!output.contains("TEAM_AGENT_"));
            assert!(output.lines().any(|l| l == "TMUX_PANE=%7"));
            assert!(output.lines().any(|l| l == "TMUX=/tmp/owned.sock,1,0"));
        }
    }
}
