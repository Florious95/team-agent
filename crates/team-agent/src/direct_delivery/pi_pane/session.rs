//! Session selectors are identity evidence only, never an indication of mode.
use super::{output, tmux, Duration, Instant, Path, Value};

// Inside an existing tmux pane the shell stays alive and Team Agent
// itself waits for Pi. Only the original launcher's child can first bind.
pub(super) fn exec_supervised(occupant: &Value, native: &Value) -> bool {
    let supervisor = &native["pi_supervisor"];
    let Some(pid) = occupant["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) else {
        return false;
    };
    crate::platform::argv::parent_pid(pid).is_some_and(|parent| {
        supervisor["pid"] == parent
            && crate::lifecycle::carrier::birth_identity(parent)
                .is_some_and(|birth| supervisor["birth"] == birth)
    })
}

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
    let name = launch
        .rsplit_once(" --name ")?
        .1
        .split_ascii_whitespace()
        .next()?;
    if !receipt.contains(crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION)
        || name.trim_matches('\'') != agent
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
pub(super) fn shell_session(pi: &super::PiPane) -> Option<String> {
    let occupant = &pi.occupant;
    let root = pi.root;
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
    let cwd = Path::new(occupant["cwd"].as_str()?);
    if let Some(argv) = crate::platform::argv::argv_tokens(pid) {
        // After a title rewrite Darwin may return environment entries beyond
        // the shortened argv. Don't interpret them as command arguments.
        let args: Vec<_> = argv
            .iter()
            .map(String::as_str)
            .take_while(|s| !s.contains('='))
            .collect();
        if args.iter().any(|s| is_selector(s)) {
            return selected(&args, cwd);
        }
    }
    let socket = occupant["socket"].as_str()?;
    let pane = occupant["pane"].as_str()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut command = tmux(socket);
    let stale = pi.alternate && pi.rpc;
    if stale {
        command.args(["display-message", "-p", "-t", pane, "#{cursor_y}", ";"]);
    }
    command.args(["capture-pane", "-p", "-t", pane]);
    if !stale {
        command.args(["-J", "-S", "-200"]);
        if pi.alternate {
            command.arg("-a");
        }
    }
    let capture = output(&command, deadline).ok()?;
    let mut rows: Vec<_> = capture.lines().collect();
    if stale {
        // A hard TUI exit can disable wrapping. Bash overwrites its own
        // prompt, but an intact selector on the launch row is still usable.
        // Ignore old editor cells after the live RPC cursor.
        let y = rows.first()?.parse::<usize>().ok()?;
        rows.truncate(y + 1);
        if rows
            .last()?
            .starts_with("Warning: No project session found with id '")
        {
            rows.pop();
        }
        if let [.., notice, line] = rows.as_slice() {
            if notice.trim().starts_with("Killed:") || notice.trim() == "Killed" {
                let args = line.split_once("$ ").map_or(*line, |(_, args)| args);
                return shell_line(args, cwd);
            }
        }
    }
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
    if line.split_ascii_whitespace().next()?.rsplit('/').next()? != "pi" {
        return None;
    }
    shell_line(&line, cwd)
}

fn shell_line(line: &str, cwd: &Path) -> Option<String> {
    if line.contains([';', '|', '&', '$', '`', '<', '>', '#', '\\']) {
        return None;
    }
    selected(&words(line.trim_end().trim_end_matches('─')), cwd)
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
    let words = words(command);
    let start = words
        .iter()
        .position(|s| s.rsplit('/').next() == Some("pi"))?;
    selected(&words[start..], cwd)
}

fn words(command: &str) -> Vec<&str> {
    command
        .split_ascii_whitespace()
        .map(|s| s.trim_matches(['"', '\'']))
        .collect()
}

fn is_selector(s: &str) -> bool {
    matches!(
        s,
        "--session"
            | "--session-id"
            | "--no-session"
            | "--fork"
            | "--continue"
            | "-c"
            | "--resume"
            | "-r"
    )
}

fn selected(words: &[&str], cwd: &Path) -> Option<String> {
    let mut selectors = words.iter().enumerate().filter(|(_, s)| is_selector(s));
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
