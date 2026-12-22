//! Session selectors are identity evidence only, never an indication of mode.
use super::{output, tmux, Duration, Instant, Path, Value};

// Node may replace its entire argument vector with "pi". A shell's
// pane_start_command belongs to the shell, not its current child. Only
// consider a literal launch at its latest prompt, never an older command,
// a turn in the editor, or the content of an RPC response.
pub(super) fn shell_session(occupant: &Value, root: u32, alternate: bool) -> Option<String> {
    let pid = u32::try_from(occupant["pid"].as_u64()?).ok()?;
    if pid == root || crate::platform::argv::parent_pid(pid)? != root {
        return None;
    }
    let image = team_agent_contract::host::process::process_executable_path(root).ok()?;
    if !matches!(
        image.file_name()?.to_str()?,
        "bash" | "zsh" | "sh" | "dash" | "fish" | "ksh"
    ) {
        return None;
    }
    let mut command = tmux(occupant["socket"].as_str()?);
    command.args([
        "capture-pane",
        "-p",
        "-J",
        "-S",
        "-200",
        "-t",
        occupant["pane"].as_str()?,
    ]);
    if alternate {
        command.arg("-a");
    }
    let capture = output(&command, Instant::now() + Duration::from_secs(1)).ok()?;
    let line = capture.lines().rev().find_map(|line| {
        // Pi displays prior shell-tool calls as indented "$ ..." rows.
        if line.starts_with(char::is_whitespace) {
            return None;
        }
        let mark = line.find(['$', '%', '#', '❯'])?;
        let (prompt, rest) = line.split_at(mark);
        let args = rest.trim_start_matches(['$', '%', '#', '❯']);
        // In particular, don't parse a string in an RPC JSON response.
        (prompt
            .chars()
            .all(|c| c.is_alphanumeric() || " ~.:@_/-".contains(c))
            && (args.starts_with(' ') || args.is_empty()))
        .then_some(args.trim_start())
    })?;
    if line.contains([';', '|', '&', '$', '`', '<', '>', '#', '\\'])
        || line.split_ascii_whitespace().next()?.rsplit('/').next()? != "pi"
    {
        return None;
    }
    launch_session(line, Path::new(occupant["cwd"].as_str()?))
}

pub(super) fn launch_session(command: &str, cwd: &Path) -> Option<String> {
    let words: Vec<_> = command
        .split_ascii_whitespace()
        .map(|s| s.trim_matches(['"', '\'']))
        .collect();
    let mut selectors = words
        .iter()
        .enumerate()
        .skip_while(|(_, s)| s.rsplit('/').next() != Some("pi"))
        .filter(|(_, s)| {
            matches!(
                **s,
                "--session"
                    | "--session-id"
                    | "--no-session"
                    | "--fork"
                    | "--continue"
                    | "-c"
                    | "--resume"
                    | "-r"
            )
        });
    let (index, &selector) = selectors.next()?;
    if !matches!(selector, "--session" | "--session-id") || selectors.next().is_some() {
        return None;
    }
    let value = *words.get(index + 1)?;
    if value.len() == 36 && value.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
        return Some(value.to_owned());
    }
    if selector != "--session" || !value.ends_with(".jsonl") {
        return None;
    }
    crate::provider::session_scan::pi::session_in(&cwd.join(value), cwd)
}
