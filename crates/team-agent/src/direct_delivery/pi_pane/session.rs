//! Session selectors are identity evidence only, never an indication of mode.
use super::{output, tmux, Duration, Instant, Path, PiPane, Value};

#[derive(PartialEq)]
pub(in crate::direct_delivery) enum Paste {
    Flag(bool),
    LegacyEditor,
    LegacyRpc(String),
    Unknown,
}

// Cache scrolled-off launch evidence only for this process lifetime.
pub(super) fn inherit_launch(prior: &Value, current: &mut Value) {
    if [
        "pid",
        "birth",
        "socket",
        "server",
        "server_birth",
        "pane",
        "cwd",
    ]
    .iter()
    .all(|&k| prior[k] == current[k])
    {
        for key in ["rpc_launch", "primary_line"] {
            if let Some(value) = prior.get(key) {
                current[key] = value.clone();
            }
        }
    }
}

// After SIGKILL the alternate screen can retain the old Pi's selector.
// Only a later primary position can prove a new fullscreen launch.
pub(super) fn proves_launch(
    pi: &PiPane,
    old: &Value,
    next: &Value,
    expected: Option<&str>,
) -> bool {
    expected.is_some() && expected == next["session"].as_str() && fresh_primary(pi, old, next)
}

fn fresh_primary(pi: &PiPane, old: &Value, next: &Value) -> bool {
    !pi.alternate
        || pi.rpc
        || next["primary_line"].as_u64().is_none_or(|line| {
            old["primary_line"]
                .as_u64()
                .is_some_and(|previous| previous < line)
        })
}

// A verified Pi ancestor's session ID outranks stale text, never a live selector.
pub(super) fn caller_id(pi: &PiPane, prior: &Value, mut current: Value) -> Result<Value, String> {
    if let Ok(id) = std::env::var("PI_SESSION_ID") {
        if id.is_empty()
            || current["session"].is_string()
                && current["session"] != id
                && fresh_primary(pi, prior, &current)
        {
            return Err(super::CLAIM.into());
        }
        current["session"] = Value::String(id);
    }
    Ok(current)
}

// In an existing pane only the original launcher's child can first bind.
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
pub(super) fn supervised(
    pid: u32,
    root: u32,
    agent: &str,
    cwd: &Path,
) -> Option<(Option<String>, bool)> {
    if pid == root || crate::platform::argv::parent_pid(pid)? != root {
        return None;
    }
    let argv = crate::platform::argv::argv_tokens(root)?;
    let [sh, flag, script] = argv.as_slice() else {
        return None;
    };
    if sh.rsplit('/').next()? != "sh" {
        return None;
    }
    let (launch, receipt) = script.rsplit_once(" ; rc=$?; tmux ")?;
    if !receipt.contains(crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION) {
        return None;
    }
    if flag == "-c" {
        let (session, rpc, _) = direct_launch(launch, Some(agent), cwd)?;
        return Some((Some(session), rpc));
    }
    if flag != "-lc" {
        return None;
    }
    let launch = launch.strip_suffix(" 9>&-").unwrap_or(launch);
    let name = launch
        .rsplit_once(" --name ")?
        .1
        .split_ascii_whitespace()
        .next()?;
    if name.trim_matches('\'') != agent {
        return None;
    }
    let (_, args) = launch.split_once(" pi -e ")?;
    let args = format!("pi -e {args}");
    let rpc = worker_options(&args).is_some_and(|(_, tail)| literal_rpc(tail));
    Some((launch_session(&args, cwd), rpc))
}

// Only accept literal words as emitted by shell_quote or an all-quoted
// re-launch. Never interpret shell syntax or scan the role text as options.
fn direct_launch(
    launch: &str,
    agent: Option<&str>,
    cwd: &Path,
) -> Option<(String, bool, Vec<String>)> {
    static WORD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\A(?:'((?:[^']|'\\'')*)'|([a-zA-Z0-9_./:=-]+))(?: |\z)").unwrap()
    });
    let (_, body) = launch.strip_suffix(" )")?.split_once(" && ( ")?;
    let mut rest = body.strip_prefix("exec ").or_else(|| {
        body.strip_prefix("if [ -n \"${_ta_initial_")?
            .split_once("; exec ")
            .map(|(_, args)| args)
    })?;
    let mut args = Vec::new();
    while !rest.is_empty() {
        let word = WORD.captures(rest)?;
        let value = word.get(1).or_else(|| word.get(2))?.as_str();
        args.push(value.replace("'\\''", "'"));
        rest = &rest[word.get(0)?.end()..];
    }
    if args.first()?.as_str() != "pi" {
        return None;
    }
    let (mut extension, mut named, mut rpc) = (false, false, false);
    let mut session = None;
    let mut stable = vec![];
    let mut i = 1;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = || args.get(i + 1).map(String::as_str);
        match flag {
            "-e" if !extension && Path::new(value()?).ends_with("team-mcp.ts") => extension = true,
            "--name" if !named && agent.is_none_or(|a| value() == Some(a)) => named = true,
            "--mode" if !rpc && value()? == "rpc" => {
                rpc = true;
                i += 2;
                continue;
            }
            "--session" | "--session-id" if session.is_none() => {
                session = Some(selected(&[flag, value()?], cwd)?);
                i += 2;
                continue;
            }
            "--append-system-prompt"
            | "--session-dir"
            | "--model"
            | "--thinking"
            | "--use-theme"
            | "--tui-mode"
            | "--provider"
            | "--api-key" => {}
            "--offline" | "--no-skills" | "--no-prompt-templates" | "--no-themes" => {
                stable.push(args[i].clone());
                i += 1;
                continue;
            }
            _ => return None,
        }
        stable.extend_from_slice(args.get(i..i + 2)?);
        i += 2;
    }
    (extension && named).then_some((session?, rpc, stable))
}

// A replacement may change the mode and spell the same UUID as a validated
// session file. The supervisor, role, extension and all other options are fixed.
pub(crate) fn replay_identity(root: u32, cwd: &Path) -> Option<Vec<String>> {
    let argv = crate::platform::argv::argv_tokens(root)?;
    let [sh, flag, script] = argv.as_slice() else {
        return None;
    };
    if sh.rsplit('/').next()? != "sh" || flag != "-c" {
        return None;
    }
    let (launch, receipt) = script.rsplit_once(" ; rc=$?; tmux ")?;
    let (session, _, mut stable) = direct_launch(launch, None, cwd)?;
    stable.push(session);
    stable.push(launch.split_once("; exec ")?.0.to_owned());
    stable.push(receipt.to_owned());
    Some(stable)
}

// On tmux 3.3-3.6 a missing bracket flag is not an off flag. A raw
// editor candidate still needs visible composer proof in settled(); RPC
// needs an explicit launch, never just a canonical tty or an empty screen.
pub(super) fn classify_legacy(
    pi: &mut PiPane,
    version: &str,
    current: &str,
    command: &str,
    supervisor: Option<bool>,
    overlay: bool,
    prior: &Value,
) {
    let canonical = pi.rpc;
    if !matches!(
        version.trim_end_matches(|c: char| c.is_ascii_alphabetic()),
        "3.3" | "3.4" | "3.5" | "3.6"
    ) {
        pi.paste = Paste::Unknown;
        return;
    }
    inherit_launch(prior, &mut pi.occupant);
    let rpc = launched_rpc(pi, command, supervisor);
    pi.paste = if rpc
        && !overlay
        && (!pi.alternate || canonical)
        // macOS tmux can report the waiting supervisor's image instead
        // of its foreground child. A shell label alone never proves RPC.
        && (matches!(current, "pi" | "node" | "bun")
            || supervisor == Some(true)
                && pi.occupant["session"].is_string()
                && matches!(current, "sh" | "bash" | "dash")
                && team_agent_contract::host::process::process_executable_path(pi.root)
                    .is_ok_and(|path| matches!(path.file_name().and_then(|s| s.to_str()), Some("sh" | "bash" | "dash"))))
    {
        pi.occupant["rpc_launch"] = Value::Bool(true);
        Paste::LegacyRpc(current.to_owned())
    } else if !rpc && !canonical {
        Paste::LegacyEditor
    } else {
        Paste::Unknown
    };
    pi.rpc = matches!(pi.paste, Paste::LegacyRpc(_));
}

fn launched_rpc(pi: &PiPane, command: &str, supervisor: Option<bool>) -> bool {
    let pid = pi.occupant["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok());
    let argv = pid.and_then(live_argv).unwrap_or_default();
    // Intact process arguments outrank any text left on the terminal.
    if argv.len() > 1 {
        return rpc_mode(&argv.iter().map(String::as_str).collect::<Vec<_>>());
    }
    if pi.occupant["rpc_launch"] == true {
        return true;
    }
    if let Some(rpc) = supervisor {
        return rpc;
    }
    if pid != Some(pi.root) {
        return shell_rpc(pi);
    }
    // tmux quotes both single-string commands and the script of sh -lc.
    let line = command
        .strip_prefix("sh -lc \"")
        .or_else(|| command.strip_prefix('"'))
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(command);
    if worker_launch(line) {
        return worker_options(line).is_some_and(|(_, tail)| literal_rpc(tail));
    }
    words(line)
        .iter()
        .any(|s| s.rsplit('/').next() == Some("pi"))
        && literal_rpc(line)
}

fn live_argv(pid: u32) -> Option<Vec<String>> {
    // After a title rewrite Darwin may return environment entries beyond
    // the shortened argv. Don't interpret them as command arguments.
    let mut argv = crate::platform::argv::argv_tokens(pid)?;
    if let Some(end) = argv
        .iter()
        .position(|s| !s.starts_with('-') && s.contains('='))
    {
        argv.truncate(end);
    }
    Some(argv)
}

fn literal_rpc(line: &str) -> bool {
    // Don't mistake an example inside quoted text or a compound shell
    // command for two literal launch arguments.
    if line.contains([';', '|', '&', '$', '`', '<', '>', '#', '\\'])
        || line
            .split_ascii_whitespace()
            .any(|s| s.matches(['\'', '"']).count() % 2 != 0)
    {
        return false;
    }
    rpc_mode(&words(line))
}

fn rpc_mode(args: &[&str]) -> bool {
    let options = args.split(|s| *s == "--").next().unwrap_or_default();
    let mut modes = options.iter().enumerate().filter(|(_, s)| **s == "--mode");
    modes
        .next()
        .is_some_and(|(i, _)| options.get(i + 1) == Some(&"rpc"))
        && modes.next().is_none()
}

// Node may replace its entire argument vector with "pi". A shell's
// pane_start_command belongs to the shell, not its current child. Only
// consider a literal launch at its latest prompt, never an older command,
// a turn in the editor, or the content of an RPC response.
pub(super) fn shell_session(pi: &PiPane, current: &mut Value, prior: &Value) -> Option<String> {
    let occupant = &pi.occupant;
    let pid = shell_child(pi)?;
    let cwd = Path::new(occupant["cwd"].as_str()?);
    if let Some(argv) = live_argv(pid) {
        let args: Vec<_> = argv.iter().map(String::as_str).collect();
        if args.len() > 1 {
            return selected(&args, cwd);
        }
    }
    let (line, position) = shell_launch(pi, false)?;
    current["primary_line"] = Value::from(position);
    // An explicit claim may replace the Pi without advancing the saved
    // primary. Never attach the previous conversation to the new PID.
    if prior.is_object() && !fresh_primary(pi, prior, current) {
        if prior["pid"] != current["pid"] || prior["birth"] != current["birth"] {
            return None;
        }
        return prior["session"].as_str().map(str::to_owned);
    }
    selected(&words(&line), cwd)
}

fn shell_child(pi: &PiPane) -> Option<u32> {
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
    Some(pid)
}

// A previous editor may remain visible above the prompt. Disregard it
// only when a fresh shell capture proves the RPC launch and no editor
// or other unexplained output follows it.
pub(super) fn shell_rpc(pi: &PiPane) -> bool {
    shell_launch(pi, true).is_some_and(|(line, _)| literal_rpc(&line))
}

fn shell_launch(pi: &PiPane, for_mode: bool) -> Option<(String, u64)> {
    shell_child(pi)?;
    let occupant = &pi.occupant;
    let socket = occupant["socket"].as_str()?;
    let pane = occupant["pane"].as_str()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut command = tmux(socket);
    let stale = pi.alternate && pi.rpc;
    if pi.alternate {
        command.args([
            "display-message",
            "-p",
            "-t",
            pane,
            "#{history_size}:#{alternate_saved_y}:#{cursor_y}",
            ";",
        ]);
    }
    command.args(["capture-pane", "-p", "-t", pane]);
    if !stale {
        command.args(["-J", "-S", "-200"]);
        if pi.alternate {
            command.arg("-a");
        }
    }
    let capture = output(&command, deadline).ok()?;
    // Sample the saved cursor and capture in one tmux command queue.
    // Scrollback counts lines that passed the top edge. Reserve zero
    // for a launch on the active primary, not a saved screen.
    let mut lines = capture.lines();
    let (position, cursor) = if pi.alternate {
        let mut fields = lines.next()?.split(':');
        let history = fields.next()?.parse::<u64>().ok()?;
        let saved = fields.next()?.parse::<u64>().ok()?;
        (
            history.checked_add(saved)?.checked_add(1)?,
            fields.next()?.parse().ok()?,
        )
    } else {
        (0, 0)
    };
    let mut rows: Vec<_> = lines.collect();
    if stale {
        // A hard TUI exit can disable wrapping. Bash overwrites its own
        // prompt, but an intact selector on the launch row is still usable.
        // Ignore old editor cells after the live RPC cursor.
        rows.truncate(cursor);
        if rows
            .last()?
            .starts_with("Warning: No project session found with id '")
        {
            rows.pop();
        }
        if let [.., notice, line] = rows.as_slice() {
            if notice.trim().starts_with("Killed:") || notice.trim() == "Killed" {
                let args = line.split_once("$ ").map_or(*line, |(_, args)| args);
                return Some((shell_line(args)?, position));
            }
        }
    }
    let (index, prompt, args) = rows.iter().enumerate().rev().find_map(|(i, line)| {
        // Pi displays prior shell-tool calls as indented "$ ..." rows.
        if line.starts_with(char::is_whitespace) || line.starts_with('{') {
            return None;
        }
        let mark = line.find(['$', '%', '#', '❯'])?;
        let (prompt, rest) = line.split_at(mark);
        let args = rest.trim_start_matches(['$', '%', '#', '❯']);
        (args.starts_with(' ') || args.is_empty()).then_some((i, prompt, args.trim_start()))
    })?;
    // Validate the newest prompt only. An unfamiliar prompt must not
    // cause a backwards search for a previous process's launch.
    if !prompt
        .chars()
        .all(|c| c.is_alphanumeric() || " ~.:@_/-[]()".contains(c))
    {
        return None;
    }
    // ZLE redraws long commands with hard line breaks that -J can't join.
    // After a hard TUI exit the prompt can also overwrite part of a ruler.
    let width = super::super::pane_width(socket, pane, deadline)?;
    let mut line = args.to_owned();
    let mut end = index + 1;
    for pair in rows[index..].windows(2) {
        if pair[0].chars().count() != width || pair[0].ends_with('─') {
            break;
        }
        line.push_str(pair[1]);
        end += 1;
    }
    // Never borrow an older selector across a prompt we cannot parse.
    // The alternate editor is on a different screen. A regular editor
    // draws indented transcript rows and rulers, then its own footer.
    let regular = !for_mode && !pi.rpc && !pi.alternate;
    let mut tail = &rows[end..];
    if regular {
        if let Some(border) = tail.iter().rposition(|s| s.starts_with('─')) {
            tail = &tail[..=border];
        }
    }
    if line.split_ascii_whitespace().next()?.rsplit('/').next()? != "pi"
        || !for_mode && !pi.rpc && literal_rpc(&line)
        || !tail.iter().enumerate().all(|(i, s)| {
            s.trim().is_empty()
                || s.starts_with("Warning: No project session found with id '")
                || node_warning(s)
                || stale && i > 0 && s.len() == width && clipped_reply(tail[i - 1], s)
                // A SIGKILL can leave wrapping disabled. Only a proven
                // RPC process may explain clipped protocol output; never
                // use such fragments to authorize a session or a launch.
                || for_mode && stale && pi.occupant["rpc_launch"] == true
                    && s.len() == width
                    && (s.starts_with(r#"{"type":""#) || s.starts_with(r#"{"id":"ta-"#))
                || regular && s.starts_with([' ', '─'])
                || serde_json::from_str::<Value>(s).is_ok_and(|v| v["type"].is_string())
        })
    {
        return None;
    }
    Some((shell_line(&line)?, position))
}

// With wrapping disabled even the first get_state response can be
// clipped. Require its intact, immediately preceding request echo.
fn clipped_reply(request: &str, line: &str) -> bool {
    let Ok(request) = serde_json::from_str::<Value>(request) else {
        return false;
    };
    if !request["type"].is_string() {
        return false;
    }
    let id = request
        .get("id")
        .map(|id| format!(r#""id":{id},"#))
        .unwrap_or_default();
    line.starts_with(&format!(
        r#"{{{id}"type":"response","command":{},"success":"#,
        request["type"]
    ))
}

fn node_warning(line: &str) -> bool {
    let Some((pid, rest)) = line
        .strip_prefix("(node:")
        .and_then(|s| s.split_once(") [DEP"))
    else {
        return false;
    };
    pid.parse::<u32>().is_ok()
        && rest
            .split_once("] DeprecationWarning: ")
            .is_some_and(|(code, _)| code.len() == 4 && code.bytes().all(|b| b.is_ascii_digit()))
}

fn shell_line(line: &str) -> Option<String> {
    if line.contains([';', '|', '&', '$', '`', '<', '>', '#', '\\']) {
        return None;
    }
    Some(line.trim_end().trim_end_matches('─').to_owned())
}

// The worker's shell-quoted role is never session or mode evidence.
fn worker_launch(command: &str) -> bool {
    command.contains("pi -e ") && command.contains(" --append-system-prompt '")
}

fn worker_options(command: &str) -> Option<(&str, &str)> {
    command
        .rsplit_once("' --session-dir ")?
        .1
        .rsplit_once(" --name ")
}

pub(super) fn launch_session(command: &str, cwd: &Path) -> Option<String> {
    if worker_launch(command) {
        let (options, _) = worker_options(command)?;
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
