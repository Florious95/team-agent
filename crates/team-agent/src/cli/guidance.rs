#![deny(dead_code, unused_imports, unused_variables)]

use std::path::Path;

pub(crate) fn leader_claim_action(workspace: &std::path::Path, team: Option<&str>) -> String {
    let workspace = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    format!("team-agent claim-leader --workspace {}{}",
        shell_quote(&workspace.to_string_lossy()),
        team.map(|team| format!(" --team {}", shell_quote(team))).unwrap_or_default())
}

#[cfg(test)]
pub(crate) fn split_shell_argv(command: &str) -> Vec<String> {
    let mut argv = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match (quote, ch) {
            (None, '\'') | (None, '"') => quote = Some(ch),
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    argv.push(std::mem::take(&mut current));
                }
            }
            (_, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        argv.push(current);
    }
    argv
}

pub(crate) fn send_command(agent: &str, workspace: &Path, team: Option<&str>) -> Option<String> {
    let workspace = workspace.to_str()?;
    let mut command = format!(
        "team-agent send {} {} --workspace {}",
        shell_quote(agent),
        shell_quote("Complete the task and reply to the leader."),
        shell_quote(workspace)
    );
    if let Some(team) = team {
        command.push_str(" --team ");
        command.push_str(&shell_quote(team));
    }
    Some(command)
}

pub(crate) fn shell_quote(value: &str) -> String {
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b':')
    }) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}
