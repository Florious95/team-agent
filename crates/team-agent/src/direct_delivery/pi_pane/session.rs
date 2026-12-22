//! Session selectors are identity evidence only, never an indication of mode.
use super::{output, tmux, Duration, Instant, Path, Value};

// Team Agent's one-shot supervisor runs Pi as a direct child, then
// writes its exit receipt and becomes an inert tail, never another Pi.
// Check the *live parent's* invocation, not a pane's historical launch.
pub(super) fn supervised(pid: u32, root: u32, agent: &str) -> Option<String> {
    if pid == root || crate::platform::argv::parent_pid(pid)? != root {
        return None;
    }
    let argv = crate::platform::argv::argv_tokens(root)?;
    let [sh, flag, script] = argv.as_slice() else {
        return None;
    };
    if sh.rsplit('/').next()? != "sh" || flag != "-lc" {
        return None;
    }
    let (launch, receipt) = script.rsplit_once(" ; rc=$?; tmux ")?;
    let launch = launch.strip_suffix(" 9>&-").unwrap_or(launch);
    if !receipt.contains(crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION)
        || launch.rsplit_once(" --name ")?.1.trim_matches('\'') != agent
    {
        return None;
    }
    let (_, args) = launch.split_once(" pi -e ")?;
    Some(format!("pi -e {args}"))
}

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
    let socket = occupant["socket"].as_str()?;
    let pane = occupant["pane"].as_str()?;
    let mut command = tmux(socket);
    command.args(["capture-pane", "-p", "-J", "-S", "-200", "-t", pane]);
    if alternate {
        command.arg("-a");
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    let capture = output(&command, deadline).ok()?;
    let rows: Vec<_> = capture.lines().collect();
    let (index, args) = rows.iter().enumerate().rev().find_map(|(i, line)| {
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
        .then_some((i, args.trim_start()))
    })?;
    // ZLE redraws long commands with hard line breaks that -J can't join.
    // After a hard TUI exit the prompt can also overwrite part of a ruler.
    let width = super::super::pane_width(socket, pane, deadline)?;
    let mut line = args.to_owned();
    for pair in rows[index..].windows(2) {
        if pair[0].chars().count() != width || pair[0].ends_with('─') {
            break;
        }
        line.push_str(pair[1]);
    }
    let line = line.trim_end().trim_end_matches('─');
    if line.contains([';', '|', '&', '$', '`', '<', '>', '#', '\\'])
        || line.split_ascii_whitespace().next()?.rsplit('/').next()? != "pi"
    {
        return None;
    }
    launch_session(line, Path::new(occupant["cwd"].as_str()?))
}

pub(super) fn launch_session(command: &str, cwd: &Path) -> Option<String> {
    // The launcher puts --session-dir and the selector *after* the
    // shell-quoted role. Examples in a role are not actual selectors.
    if command.contains("pi -e ") && command.contains(" --append-system-prompt '") {
        let (_, tail) = command.rsplit_once("' --session-dir ")?;
        let (options, _) = tail.rsplit_once(" --name ")?;
        if let Some((_, path)) = options.rsplit_once(" --session ") {
            let path = path.trim_matches('\'');
            if !path.ends_with(".jsonl") {
                return None;
            }
            return crate::provider::session_scan::pi::session_in(&cwd.join(path), cwd);
        }
        return uuid(options.rsplit_once(" --session-id ")?.1);
    }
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
    if selector == "--session" && value.ends_with(".jsonl") {
        return crate::provider::session_scan::pi::session_in(&cwd.join(value), cwd);
    }
    uuid(value)
}

fn uuid(value: &str) -> Option<String> {
    (value.len() == 36 && value.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'))
        .then(|| value.to_owned())
}
