//! Extras are literal argv, never a shell command. Inspect only switch names
//! (and Codex override keys); neither diagnostics nor receipts contain values.
use crate::model::{enums::Provider, yaml::Value};
use crate::provider::argv_route;

#[derive(Clone, Copy, PartialEq)]
enum Arity {
    Switch,
    Required,
    Optional,
}
use Arity::{Optional, Required, Switch};

fn flag(token: &str) -> &str {
    if token.starts_with("--") {
        token.split_once('=').map_or(token, |(name, _)| name)
    } else if token.starts_with('-') {
        token.get(..2).unwrap_or(token)
    } else {
        token
    }
}

fn managed(provider: &str, name: &str) -> Option<Arity> {
    Some(match provider {
        "agy_tui" | "agy" => match name {
            "--settings"
            | "--model"
            | "--conversation"
            | "--prompt"
            | "--prompt-interactive"
            | "-i"
            | "--input-format"
            | "--output-format"
            | "--json-schema"
            | "--remote-agent"
            | "--project"
            | "--new-project" => Required,
            "--resume" | "-r" | "--print" | "-p" => Optional,
            "--dangerously-skip-permissions" | "--continue" | "-c" => Switch,
            _ => return None,
        },
        "codex_tui" | "codex" | "codex_app_server" => match name {
            "--model" | "-m" | "--sandbox" | "-s" | "--cd" | "-C" | "--remote" | "-c" | "--config" => Required,
            "--dangerously-bypass-approvals-and-sandbox" | "--no-alt-screen" | "--no-daemon" | "--last" => Switch,
            "--worktree" | "--cloud" => Optional,
            "--stdio" | "--print-startup-config" if provider == "codex_app_server" => Switch,
            _ if provider == "codex_app_server" && (name == "--listen" || name.starts_with("--ws-")) => Required,
            _ => return None,
        },
        "claude" | "claude_code" | "claude-code" | "claude_tui" | "claude_stream" => match name {
            "--model"
            | "--effort"
            | "--append-system-prompt"
            | "--mcp-config"
            | "--permission-mode"
            | "--session-id"
            | "--name"
            | "-n"
            | "--input-format"
            | "--output-format" => Required,
            "--dangerously-skip-permissions"
            | "--continue"
            | "-c"
            | "--fork-session"
            | "--print"
            | "-p"
            | "--tmux"
            | "--bg" => Switch,
            "--resume" | "-r" | "--worktree" | "-w" | "--cloud" | "--teleport" | "--from-pr" => Optional,
            "--allowedTools" | "--allowed-tools" if matches!(provider, "claude_tui" | "claude_stream") => Required,
            "--verbose" | "--replay-user-messages" if provider == "claude_stream" => Switch,
            "--permission-prompt-tool" if provider == "claude_stream" => Required,
            _ => return None,
        },
        "grok" | "grok_build" => match name {
            "--model" | "-m" | "--cwd" | "--leader-socket" | "--rules" | "--effort" | "--reasoning-effort"
            | "--session-id" | "-s" | "--output-format" | "--permission-mode" => Required,
            "--resume" | "-r" | "--worktree" | "-w" | "--single" | "-p" => Optional,
            "--always-approve" | "--continue" | "-c" => Switch,
            _ if name.starts_with("--fork") || name.starts_with("--prompt-") => Optional,
            _ => return None,
        },
        "grok_acp" => match name {
            "--model" | "-m" | "--leader-socket" | "--reasoning-effort" | "--effort" | "--permission-mode"
            | "--allow" => Required,
            "--no-leader" | "--leader" | "--always-approve" => Switch,
            _ => return None,
        },
        "cursor" | "cursor_acp" => match name {
            "--model" | "--workspace" | "--output-format" | "--api-key" => Required,
            "--resume" | "--worktree" | "-w" => Optional,
            "--approve-mcps" | "--trust" | "--force" | "-f" | "--yolo" | "--continue" | "--print" | "-p" => Switch,
            _ => return None,
        },
        "kiro" => match name {
            "--agent" | "--model" | "--effort" | "--resume-id" => Required,
            "--require-mcp-startup" | "--trust-all-tools" | "--resume" => Switch,
            _ => return None,
        },
        "copilot" => match name {
            "--model"
            | "--additional-mcp-config"
            | "--session-id"
            | "--name"
            | "-n"
            | "--prompt"
            | "-p"
            | "--interactive"
            | "-i"
            | "-C" => Required,
            "--resume" | "-r" => Optional,
            "--no-color"
            | "--no-auto-update"
            | "--no-remote"
            | "--disable-builtin-mcps"
            | "--continue"
            | "--acp"
            | "--allow-all-tools"
            | "--allow-all"
            | "--yolo" => Switch,
            _ => return None,
        },
        "gemini_cli" => match name {
            "--model"
            | "-m"
            | "--prompt"
            | "-p"
            | "--prompt-interactive"
            | "-i"
            | "--resume"
            | "-r"
            | "--approval-mode" => Required,
            "--yolo" | "-y" => Switch,
            _ => return None,
        },
        "pi" | "pi_tui" => match name {
            "--model"
            | "--thinking"
            | "--provider"
            | "--api-key"
            | "--append-system-prompt"
            | "--system-prompt"
            | "--session"
            | "--fork"
            | "--session-id"
            | "--session-dir"
            | "--agent-dir"
            | "--name"
            | "-n"
            | "--export"
            | "--extension"
            | "-e"
            | "--tools"
            | "-t"
            | "--exclude-tools"
            | "-xt" => Required,
            "--list-models" => Optional,
            "--no-session" | "--continue" | "-c" | "--resume" | "-r" | "--print" | "-p"
            | "--no-extensions" | "--no-mcp" | "--no-tools" | "--no-builtin-tools" | "-ne"
            | "-nt" | "-nbt" => Switch,
            "--no-approve" if provider == "pi_tui" => Switch,
            "--mode" => Required,
            _ => return None,
        },
        _ => return None,
    })
}

fn provider_flag<'a>(provider: &str, token: &'a str) -> &'a str {
    if matches!(provider, "pi" | "pi_tui") {
        for alias in ["-nbt", "-ne", "-nt", "-xt"] {
            if token.starts_with(alias) {
                return alias;
            }
        }
    }
    flag(token)
}

pub(crate) fn managed_pi(token: &str) -> bool {
    managed("pi", provider_flag("pi", token)).is_some()
}

fn codex_override(provider: &str, name: &str) -> bool {
    matches!(provider, "codex_tui" | "codex" | "codex_app_server") && matches!(name, "-c" | "--config")
}

fn config_key(args: &[String], name: &str) -> Result<String, ()> {
    let suffix = &args[0][name.len()..];
    let assignment = if suffix.is_empty() {
        args.get(1).ok_or(())?.as_str()
    } else {
        suffix.strip_prefix('=').unwrap_or(suffix)
    };
    let (key, _) = assignment.split_once('=').ok_or(())?;
    let key: String = key
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\''))
        .collect();
    if key.starts_with('-') || key.split('.').any(str::is_empty) {
        return Err(());
    }
    Ok(key)
}

fn protected(key: &str) -> bool {
    [
        "model",
        "model_reasoning_effort",
        "developer_instructions",
        "mcp_servers.team_orchestrator",
        "check_for_update_on_startup",
        "tui.status_line",
        "tui.resume_cwd",
        "shell_environment_policy.inherit",
        "projects",
        "approval_policy",
        "sandbox_mode",
    ]
    .iter()
    .any(|managed| managed.split('.').zip(key.split('.')).all(|(a, b)| a == b))
}

fn advice(provider: &str, name: &str) -> &'static str {
    match name {
        "--model" | "-m" | "model" => "use --model",
        "--effort" | "--thinking" | "--reasoning-effort" | "model_reasoning_effort" => "use --effort",
        "--dangerously-skip-permissions"
        | "--dangerously-bypass-approvals-and-sandbox"
        | "--permission-mode"
        | "--always-approve"
        | "--trust-all-tools"
        | "--allow-all-tools"
        | "--allow-all"
        | "--force"
        | "-f"
        | "--yolo"
        | "-y"
        | "--no-approve"
        | "approval_policy" => "use --bypass true",
        "--agent" if provider == "kiro" => {
            "Kiro runs Team Agent's own agent file and a merged one cannot be verified; remove it"
        }
        _ => "remove it",
    }
}

pub(crate) fn validate(provider: &str, args: &[String]) -> Result<(), String> {
    if provider == "fake" {
        return Err("cli_args is not supported for provider fake".into());
    }
    let mut agent = false;
    for (i, token) in args.iter().enumerate() {
        if (i == 0 && !token.starts_with('-')) || token == "--" || token.contains('\0') {
            return Err(format!(
                "cli_args[{i}]: expected a native option, not a positional, delimiter or NUL"
            ));
        }
        let name = provider_flag(provider, token);
        if matches!(provider, "agy" | "agy_tui") && name == "--agent" {
            if agent {
                return Err(format!("cli_args[{i}]: --agent may appear only once"));
            }
            agent = true;
            agent_name(&args[i..]).map_err(|e| format!("cli_args[{i}]: {e}"))?;
        }
        if managed(provider, name).is_none()
            || (provider == "pi" && token == "--mode" && args.get(i + 1).is_some_and(|s| s == "rpc"))
        {
            continue;
        }
        let mut label = name.to_string();
        let mut hint = advice(provider, name);
        if codex_override(provider, name) {
            let key =
                config_key(&args[i..], name).map_err(|_| format!("cli_args[{i}]: {name} requires key=value"))?;
            if !protected(&key) {
                continue;
            }
            label.push(' ');
            label.push_str(&key);
            hint = advice(provider, key.split('.').next().unwrap_or_default());
        }
        return Err(format!(
            "cli_args[{i}]: {label} is managed by Team Agent for provider {provider}; {hint}"
        ));
    }
    if matches!(provider, "pi" | "pi_tui") {
        crate::pi_args::validate(args)?;
    }
    Ok(())
}

pub(crate) fn from_yaml(meta: &Value) -> Result<Vec<String>, String> {
    let args = crate::pi_args::from_yaml(meta)?;
    if meta.get("cli_args").is_some() {
        let provider = meta.get("provider").and_then(Value::as_str).unwrap_or("pi");
        #[cfg(unix)]
        let provider = crate::contract_runtime::registry::declared(provider)
            .map_or(provider, |d| crate::contract_runtime::registry::public_name(d));
        validate(provider, &args)?;
    }
    Ok(args)
}

// Pi already staged both extra lists with its MCP plan. Only the managed
// middle is eligible for placeholder expansion, including on resume.
pub(crate) fn legacy_managed(
    provider: Provider, argv: &mut Vec<String>, args: &[String],
) -> Result<std::ops::Range<usize>, String> {
    if provider != Provider::Pi {
        let end = argv.len();
        argv.extend_from_slice(args);
        return Ok(0..end);
    }
    if args.is_empty() {
        return Ok(0..argv.len());
    }
    let route = crate::pi_args::route(args)?;
    if !argv.get(1..).is_some_and(|tail| tail.starts_with(&route) && tail.ends_with(args)) {
        return Err("Pi launch arguments changed during planning".into());
    }
    Ok(1 + route.len()..argv.len() - args.len())
}

fn agent_name(args: &[String]) -> Result<&str, &'static str> {
    let name = args[0]
        .strip_prefix("--agent=")
        .or_else(|| args.get(1).map(String::as_str))
        .ok_or("--agent requires a name")?;
    if name.is_empty()
        || name.starts_with(['.', '-'])
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("invalid --agent name");
    }
    Ok(name)
}

pub(crate) fn take_agent(args: &mut Vec<String>) -> Result<Option<String>, String> {
    let Some(i) = args
        .iter()
        .take_while(|t| *t != "--")
        .position(|s| flag(s) == "--agent")
    else {
        return Ok(None);
    };
    let name = agent_name(&args[i..])?.to_owned();
    args.drain(i..i + if args[i] == "--agent" { 2 } else { 1 });
    if args.iter().take_while(|t| *t != "--").any(|s| flag(s) == "--agent") {
        return Err("--agent may appear only once".into());
    }
    Ok(Some(name))
}

// One invocation can plan a launch several times. Cache only the input
// snapshots, never the amended argv, and never put the route in the role.
#[derive(Default)]
struct Scope {
    routes: std::cell::OnceCell<Result<argv_route::Config, argv_route::RouteError>>,
    #[cfg(unix)]
    agents:
        std::collections::BTreeMap<(std::path::PathBuf, String), team_agent_contract::providers::agy::AgentSource>,
    ignored: std::collections::BTreeMap<String, Vec<String>>,
}

thread_local! {
    static SCOPE: std::cell::RefCell<Option<Scope>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn scoped<T>(run: impl FnOnce() -> T) -> T {
    let previous = SCOPE.replace(Some(Scope::default()));
    let result = run();
    SCOPE.set(previous);
    result
}

pub(crate) fn snapshot() -> Result<argv_route::Config, argv_route::RouteError> {
    SCOPE.with_borrow(|scope| match scope {
        Some(scope) => scope.routes.get_or_init(argv_route::effective).clone(),
        None => argv_route::effective(),
    })
}

pub(crate) fn ignored() -> std::collections::BTreeMap<String, Vec<String>> {
    SCOPE.with_borrow(|scope| scope.as_ref().map(|s| s.ignored.clone()).unwrap_or_default())
}

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct Extras {
    pub arguments: Vec<String>,
    pub agent: Option<team_agent_contract::providers::agy::AgentSource>,
}

#[cfg(unix)]
pub(crate) fn contract(
    provider: &str,
    seat: &str,
    project: &std::path::Path,
    args: &[String],
) -> Result<Extras, String> {
    validate(provider, args)?;
    let mut role = args.to_vec();
    let agy = matches!(provider, "agy" | "agy_tui");
    let mut agent = if agy { take_agent(&mut role)? } else { None };
    let config = snapshot().map_err(|e| e.to_string())?;
    let mut route = argv_route::key(provider)
        .and_then(|key| config.providers.get(key))
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut arguments = Vec::new();
    let mut ignored = Vec::new();
    while let Some(token) = route.first() {
        if token == "--" {
            ignored.push("--".into());
            ignored.extend(route[1..].iter().map(|_| "<positional>".to_string()));
            break;
        }
        let name = provider_flag(provider, token);
        let override_agent = agy && name == "--agent" && agent.is_some();
        let arity = if override_agent {
            Some(Required)
        } else {
            managed(provider, name)
        };
        if let Some(arity) = arity {
            let separate = name == token
                && route.get(1).is_some_and(|v| {
                    v != "--" && (arity == Required || (arity == Optional && !v.starts_with('-')))
                });
            let count = if separate { 2 } else { 1 };
            if codex_override(provider, name) && config_key(route, name).is_ok_and(|key| !protected(&key)) {
                arguments.extend_from_slice(&route[..count]);
            } else {
                ignored.push(name.to_owned());
            }
            route = &route[count..];
        } else {
            if arguments.is_empty() && !token.starts_with('-') {
                ignored.push("<positional>".into());
            } else {
                arguments.push(token.clone());
            }
            route = &route[1..];
        }
    }
    if agy && agent.is_none() {
        agent = take_agent(&mut arguments)?;
    }
    if !ignored.is_empty() {
        SCOPE.with_borrow_mut(|scope| {
            if let Some(scope) = scope {
                scope.ignored.insert(seat.into(), ignored);
            }
        });
    }
    arguments.extend(role);
    let agent = agent
        .map(|name| {
            SCOPE.with_borrow_mut(|scope| {
                let key = (project.to_owned(), name);
                if let Some(source) = scope.as_ref().and_then(|s| s.agents.get(&key)) {
                    return Ok::<_, String>(source.clone());
                }
                let home = std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_default();
                let source = team_agent_contract::providers::agy::read_agent(&key.1, project, &home)?;
                if let Some(scope) = scope {
                    scope.agents.insert(key, source.clone());
                }
                Ok(source)
            })
        })
        .transpose()?;
    Ok(Extras { arguments, agent })
}
