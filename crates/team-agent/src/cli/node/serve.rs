use super::{
    accepts, arguments, check_path, option, positional_path, split, store, ExitCode, Request, PROTOCOL,
    VERSION,
};
use crate::state::node_owner;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
};

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn expand(path: &str) -> Option<String> {
    check_path(path).ok()?;
    match path.strip_prefix("~/") {
        Some(rest) => Some(format!("{}/{rest}", std::env::var("HOME").ok()?)),
        None => Some(path.into()),
    }
}

fn roster_team(command: &str, args: &[String], workspace: &Path) -> Option<String> {
    let source =
        option(args, "--from").or_else(|| positional_path(command, "start", args).map(|i| args[i].as_str()));
    if source.is_none() && super::positions(args).next().is_some() {
        return Some("current".into());
    }
    let source = if let Some(path) = source {
        PathBuf::from(path)
    } else if workspace.join("TEAM.md").is_file() {
        workspace.to_owned()
    } else {
        fs::read_dir(workspace.join(".team"))
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("TEAM.md").is_file() && p.join("agents").is_dir())?
    };
    let roster = crate::compiler::compile_team(&source).ok()?;
    Some(roster.get("team")?.get("name")?.as_str()?.to_string())
}

fn prepare_return(command: &str, op: &str, args: &[String], holder: &str) -> (Value, Option<(String, String)>) {
    let unavailable = |reason: &str| json!({"status":"unavailable","reason":reason});
    let denied = || (unavailable("not_node_led"), None);
    if !super::requests_return(op, args) {
        return denied();
    }
    let Some(path) = option(args, "--workspace").or_else(|| {
        (op == "restart").then(|| positional_path(command, op, args).map(|i| args[i].as_str())).flatten()
    }) else {
        return denied();
    };
    let workspace = Path::new(path);
    let requested = option(args, "--team");
    let selected = node_owner::select(workspace, requested);
    let (workspace, team) = match selected.as_ref() {
        Some(s)
            if crate::lifecycle::launch::surface_has_runtime_team(&s.state, &s.team_key)
                || s.state["team_owner"].is_object() =>
        {
            (s.run_workspace.clone(), s.team_key.clone())
        }
        _ if matches!(op, "start" | "add") => {
            let Some(team) = requested.map(str::to_owned).or_else(|| roster_team(command, args, workspace))
            else {
                return denied();
            };
            (workspace.canonicalize().unwrap_or_else(|_| workspace.to_owned()), team)
        }
        _ => return denied(),
    };
    let binding = Some((team.clone(), holder.to_owned()));
    let confirmed = op == "claim-leader" && option(args, "--confirm").is_some();
    if let Some(s) = &selected {
        let state = &s.state;
        let owner = &state["team_owner"];
        if op == "send" {
            if !node_owner::is_node(owner) {
                return denied();
            }
            if !node_owner::held(state, holder) {
                return (unavailable("not_bound"), None);
            }
        } else if node_owner::is_node(owner) {
            if !confirmed && !owner["holder"].is_null() && owner["holder"] != holder {
                // Pass the proposed ID to claim_node only to enforce confirmation.
                return (unavailable("held_by_another"), if op == "claim-leader" { binding } else { None });
            }
        } else if !confirmed && !crate::leader::lease::vacant(state) {
            return denied();
        }
    }
    let Some(after) = node_owner::position(&workspace, Some(&team)) else {
        return (unavailable("cursor_unreadable"), None);
    };
    (json!({"status":"ready","workspace":workspace,"team":team,"after":after}), binding)
}

fn hold(request: &Request, holder: &str) -> Option<ExitCode> {
    let [cmd, recipient, ws, workspace, t, team, a, after, l, count, wait, seconds, json] = &request.argv[..]
    else {
        return None;
    };
    if request.content_len != 0
        || cmd != "inbox"
        || recipient != "leader"
        || ws != "--workspace"
        || t != "--team"
        || a != "--after"
        || l != "--limit"
        || wait != "--wait"
        || seconds != "300"
        || json != "--json"
        || !matches!(count.as_str(), "20" | "1")
        || !super::page::position(after)
        || !Path::new(workspace).is_absolute()
        || crate::model::paths::encode_scope_component(team).is_err()
    {
        return None;
    }
    // Only this read-only operation dies with stdin. A dropped SSH connection
    // must never interrupt a mutation in the ordinary command path.
    let (tx, eof) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = io::stdin().read(&mut [0]);
        let _ = tx.send(());
    });
    let deadline = Instant::now() + Duration::from_secs(300);
    let workspace = Path::new(workspace);
    let resolved = workspace.canonicalize().unwrap_or_else(|_| workspace.to_owned());
    let held = || {
        node_owner::select(&resolved, Some(team)).filter(|s| {
            s.team_key == *team && s.run_workspace == resolved && node_owner::held(&s.state, holder)
        })
    };
    let refused = || json!({"ok":false,"reason":"return_not_held"});
    let limit = count.parse::<usize>().ok()?;
    let mut answer = loop {
        let Some(selected) = held() else { break refused() };
        let working = selected.state["agents"]
            .as_object()
            .is_some_and(|agents| agents.values().any(|row| row["status"] != "stopped"));
        let page = match crate::inbox_store::read_after(
            &resolved,
            "leader",
            limit + 1,
            Some(team),
            after,
            None,
        ) {
            Ok(page) => page,
            Err(e) if e.starts_with("cursor_not_found:") => {
                break json!({"ok":false,"error":format!("usage error: {e}"),"action":"Use team-agent inbox --help.","log":""})
            }
            Err(_) => break json!({"ok":false,"reason":"inbox_unavailable"}),
        };
        let rows = page["messages"].as_array()?;
        if !rows.is_empty() || !working || Instant::now() >= deadline {
            let cursor = rows.iter().take(limit).next_back().map_or(&page["cursor"], |m| &m["cursor"]);
            let messages: Vec<_> =
                rows.iter().take(limit).filter_map(|m| super::page::project(m, &resolved, team)).collect();
            break json!({"ok":true,"team":team,"cursor":cursor,"active":working || rows.len() > limit,"messages":messages});
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if eof.recv_timeout(remaining.min(Duration::from_millis(300))).is_ok() {
            std::process::exit(0);
        }
    };
    if held().is_none() {
        answer = refused();
    }
    if eof.try_recv().is_ok() {
        std::process::exit(0);
    }
    println!("{answer}");
    Some(if answer["ok"] == true {
        ExitCode::Ok
    } else if answer["error"].is_string() {
        ExitCode::Usage
    } else {
        ExitCode::Error
    })
}

fn execute(request: Request, bytes: Vec<u8>, cwd: &Path, token: &str) -> Option<ExitCode> {
    let (command, args) = request.argv.split_first()?;
    if !accepts(command) || store::check_name(&request.node).is_err() {
        return None;
    }
    if let Some(reply) = &request.reply {
        if !super::valid_holder(&reply.holder) {
            return None;
        }
        if reply.hold {
            return hold(&request, &reply.holder);
        }
    }
    let (op, schema, tail) = split(command, args);
    let mut tokens = arguments::parse(schema, tail).ok()?.tokens;
    if option(&tokens, "--node").is_some() || command == "claim-leader" && option(&tokens, "--team").is_none()
    {
        return None;
    }
    if let Some(i) = positional_path(command, op, &tokens) {
        tokens[i] = expand(&tokens[i])?;
    }
    let mut temporary = None;
    for token in tokens.iter_mut().take_while(|t| t.as_str() != "--") {
        let (flag, value) = token.split_once('=').unwrap_or((token, ""));
        match flag {
            "--workspace" | "--from" => *token = format!("{flag}={}", expand(value)?),
            "--stdin" | "--file" | "--role-file" => {
                if temporary.is_some() || bytes.is_empty() {
                    return None;
                }
                let path =
                    std::env::temp_dir().join(format!("team-agent-node-{}.md", super::client::nonce()));
                let mut file = store::private_file(&path).ok()?;
                let key = if flag == "--role-file" { "--role-file" } else { "--file" };
                *token = format!("{key}={}", path.display());
                temporary = Some(Temporary(path));
                file.write_all(&bytes).ok()?;
            }
            _ => (),
        }
    }
    if !bytes.is_empty() && temporary.is_none() {
        return None;
    }

    // This machine entry runs a single request, before launching any workers.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if matches!(&*name, "TMUX" | "TMUX_PANE") || crate::layout::worker_env::framework_identity(&name) {
            std::env::remove_var(key);
        }
    }
    let binding = request.reply.as_ref().and_then(|reply| {
        let (answer, binding) = prepare_return(command, op, &tokens, &reply.holder);
        let _ = writeln!(io::stdout(), "team-agent-node scope {token} {answer}");
        let _ = io::stdout().flush();
        binding
    });
    node_owner::enter(request.node, binding, option(&tokens, "--json").is_some(), request.reply.is_some())?;
    let mut argv = request.argv[..request.argv.len() - tail.len()].to_vec();
    argv.extend(tokens);
    Some(crate::cli::run(&argv, cwd))
}

pub(in crate::cli) fn serve(args: &[String], cwd: &Path) -> ExitCode {
    let [token] = args else {
        return ExitCode::Usage;
    };
    if !super::valid_holder(token) {
        return ExitCode::Usage;
    }
    #[cfg(unix)]
    {
        // SAFETY: install the POSIX ignore disposition, not a Rust signal handler.
        // A dropped SSH session must not interrupt an already accepted mutation.
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
    }
    println!("\nteam-agent-node ready {token} {PROTOCOL} {VERSION}");
    let _ = io::stdout().flush();
    let mut input = io::stdin().lock();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) => return ExitCode::Ok, // registration handshake only
        Ok(_) if line.ends_with('\n') => (),
        _ => return ExitCode::Usage,
    }
    let Ok(request) = serde_json::from_str::<Request>(&line) else {
        return ExitCode::Usage;
    };
    let mut bytes = Vec::new();
    if input.take(request.content_len as u64).read_to_end(&mut bytes).ok() != Some(request.content_len) {
        return ExitCode::Usage;
    }
    let code = execute(request, bytes, cwd, token).unwrap_or_else(|| {
        eprintln!("error: invalid node request; nested --node is not allowed");
        ExitCode::Usage
    });
    let _ = io::stderr().flush();
    println!("\nteam-agent-node end {token} {}", code.code());
    code
}
