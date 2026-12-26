use super::{launch_session, literal_rpc, selected, worker_options, Path, Value};

// In an existing pane only the original launcher's child can first bind.
pub(in crate::direct_delivery::pi_pane) fn exec_supervised(occupant: &Value, native: &Value) -> bool {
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
pub(in crate::direct_delivery::pi_pane) fn supervised(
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
            "--name" if !named && agent.is_none_or(|a| value() == Some(a)) => {
                // The launch builder ends the managed prefix here. Check the literal
                // role tail once, and bind every word except the mode pair below.
                crate::native_args::validate("pi", args.get(i + 2..)?).ok()?;
                named = true;
            }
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
            _ if named && flag != "--mode"
                || matches!(flag, "--offline" | "--no-skills" | "--no-prompt-templates" | "--no-themes") => {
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
