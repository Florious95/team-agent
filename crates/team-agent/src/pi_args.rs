//! The role owns only the explicitly admitted Pi options. Never infer RPC from
//! a flattened command (the prompt, a theme or the machine route is data).
use crate::model::{enums::Provider, yaml::Value as Yaml};
use serde_json::Value;
use std::collections::BTreeSet;

pub fn parse(raw: &str) -> Result<Vec<String>, String> {
    let items: Value = serde_json::from_str(raw)
        .map_err(|e| format!("--cli-args: invalid JSON at {}:{}", e.line(), e.column()))?;
    strings(&items, "--cli-args")
}

fn strings(items: &Value, key: &str) -> Result<Vec<String>, String> {
    let args = items
        .as_array()
        .ok_or_else(|| format!("{key}: expected a JSON string array"))?
        .iter()
        .enumerate()
        .map(|(i, v)| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{key}[{i}]: expected string"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    validate(&args).map_err(|e| format!("{key}: {e}"))?;
    Ok(args)
}

pub fn from_row(row: &Value) -> Result<Vec<String>, String> {
    match row.get("cli_args") {
        None => Ok(vec![]),
        Some(value) if row["provider"] == "pi" => strings(value, "cli_args"),
        Some(_) => Err("cli_args requires provider pi".into()),
    }
}

pub fn from_yaml(role: &Yaml) -> Result<Vec<String>, String> {
    let Some(items) = role.get("cli_args") else {
        return Ok(vec![]);
    };
    if role
        .as_map()
        .is_some_and(|m| m.iter().filter(|(key, _)| key == "cli_args").count() != 1)
    {
        return Err("duplicate role field: cli_args".into());
    }
    if role
        .get("provider")
        .is_some_and(|v| v.as_str() != Some("pi"))
    {
        return Err("cli_args requires provider pi".into());
    }
    let items = items.as_list().ok_or("cli_args: expected a string list")?;
    let args = items
        .iter()
        .enumerate()
        .map(|(i, v)| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("cli_args[{i}]: expected string"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    validate(&args)?;
    Ok(args)
}

// The repository YAML subset accepts quoted flow lists and block lists, but
// otherwise treats a flow list of plain scalars as one string. Normalize that
// spelling only for this key; a quoted string resembling a list stays invalid.
pub(crate) fn parse_header(header: &str) -> Result<Yaml, String> {
    use crate::model::yaml;
    check_header(header)?;
    let mut meta = yaml::loads(header).map_err(|e| {
        if header.contains("cli_args") {
            "cli_args: invalid role header".into()
        } else {
            e.to_string()
        }
    })?;
    if meta.get("cli_args").and_then(Yaml::as_str).is_none() {
        return Ok(meta);
    }
    let Some(raw) = header
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim_end() == "cli_args").then_some(value.trim())
        })
        .and_then(|raw| raw.strip_prefix('['))
        .and_then(|raw| raw.strip_suffix(']'))
    else {
        return Ok(meta);
    };
    let mut items = vec![];
    let mut quote = None;
    let mut escaped = false;
    let mut begin = 0;
    for (i, c) in raw.char_indices().chain(std::iter::once((raw.len(), ','))) {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None
            } else if q == '"' && c == '\\' {
                escaped = true
            }
        } else if (c == '"' || c == '\'') && raw[begin..i].trim().is_empty() {
            quote = Some(c)
        } else if c == ',' {
            let token = raw[begin..i].trim();
            let val = yaml::loads(&format!("item: {token}"))
                .map_err(|_| format!("cli_args[{}]: invalid item", items.len()))?;
            let value = val
                .get("item")
                .and_then(Yaml::as_str)
                .ok_or_else(|| format!("cli_args[{}]: expected string", items.len()))?;
            items.push(Yaml::Str(value.to_owned()));
            begin = i + 1;
        }
    }
    if quote.is_some() {
        return Err("cli_args: unterminated quote".into());
    }
    if let Yaml::Map(fields) = &mut meta {
        if let Some((_, value)) = fields.iter_mut().find(|(k, _)| k == "cli_args") {
            *value = Yaml::List(items);
        }
    }
    Ok(meta)
}

// The legacy YAML loader overwrites duplicate keys. Reject them before parsing
// or re-rendering a patched role. Don't inspect the body or block scalars.
pub(crate) fn check_header(header: &str) -> Result<(), String> {
    if !header.contains("cli_args") {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    for (i, line) in header.lines().enumerate() {
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        if let Some((key, _)) = line.split_once(':') {
            let key = key.trim();
            if matches!(key, "'cli_args'" | "\"cli_args\"") {
                return Err(format!("invalid cli_args key at line {}", i + 1));
            }
            if matches!(key, "cli_args" | "provider" | "args") && !seen.insert(key) {
                return Err(format!("duplicate role field: {key} at line {}", i + 1));
            }
        }
    }
    Ok(())
}

pub fn validate(args: &[String]) -> Result<bool, String> {
    check(&[], args)
}

pub(crate) const RELAY_ENV: &str = "TEAM_AGENT_PI_RPC_RELAY";

// The native mode is not a transport selector. Only a new RPC seat consults
// the launch override. Older RPC seats had no transport field and always used
// a relay, even after stop removed the live socket marker.
pub(crate) fn worker_relay(args: &[String], prior: &Value) -> Result<bool, String> {
    if !validate(args)? {
        return Ok(false);
    }
    // A contextless wake can archive the entire launch before spawning.
    // Recover the most recent legacy transport, never an older generation.
    let prior = if prior["spawned_at"].is_null() && prior["pi_rpc_transport"].is_null() {
        prior["session_history"]
            .as_array()
            .and_then(|history| history.last())
            .unwrap_or(prior)
    } else {
        prior
    };
    if prior.get("pi_rpc").is_some() || prior["pi_rpc_mode"] == true {
        return Ok(true);
    }
    match prior["pi_rpc_transport"].as_str() {
        Some("relay") => Ok(true),
        Some("tmux") => Ok(false),
        Some(_) => Err("unknown Pi RPC transport".into()),
        None => Ok(std::env::var(RELAY_ENV).as_deref() == Ok("1")
            || prior["spawned_at"].is_string()
                && prior["provider"] == "pi"
                && prior["pi_editor_generation"].is_null()
                && validate(&from_row(prior)?)?),
    }
}

fn check(route: &[String], args: &[String]) -> Result<bool, String> {
    let mut seen = BTreeSet::new();
    for (key, tokens) in [("Pi route", route), ("cli_args", args)] {
        let mut i = 0;
        while i < tokens.len() {
            let flag = tokens[i].as_str();
            let error = |detail: &str| format!("{key}[{i}]: {detail}");
            if !seen.insert(flag) {
                return Err(error("duplicate switch"));
            }
            match flag {
                "--offline" | "--no-skills" | "--no-prompt-templates" | "--no-themes" => {}
                "--use-theme" | "--tui-mode" | "--mode" | "--provider" | "--api-key" => {
                    let machine = key == "Pi route";
                    if (machine && flag == "--mode")
                        || (!machine && matches!(flag, "--provider" | "--api-key"))
                    {
                        return Err(error("option not allowed"));
                    }
                    let Some(value) = tokens.get(i + 1) else {
                        return Err(error("missing value"));
                    };
                    if value.trim().is_empty()
                        || value.starts_with(['-', '@'])
                        || value.chars().any(char::is_control)
                        || (flag == "--mode" && value != "rpc")
                        || (flag == "--tui-mode"
                            && !matches!(value.as_str(), "regular" | "fullscreen"))
                    {
                        return Err(format!("{key}[{}]: invalid option value", i + 1));
                    }
                    i += 1;
                }
                _ => return Err(error("unknown or disallowed Pi argument")),
            }
            if (seen.contains("--use-theme") && seen.contains("--no-themes"))
                || (seen.contains("--mode")
                    && (seen.contains("--use-theme") || seen.contains("--tui-mode")))
            {
                return Err(format!("{key}[{i}]: conflicting Pi options"));
            }
            i += 1;
        }
    }
    Ok(seen.contains("--mode"))
}

// Planning and materialization in one CLI invocation must see a single route.
// Library callers without a CLI scope always take a fresh snapshot.
type Route = std::cell::OnceCell<Result<Vec<String>, String>>;
thread_local! {
    static ROUTE: std::cell::RefCell<Option<Route>> = const {std::cell::RefCell::new(None)};
}
pub(crate) fn scoped<T>(run: impl FnOnce() -> T) -> T {
    let previous = ROUTE.replace(Some(Default::default()));
    let result = run();
    ROUTE.set(previous);
    result
}

pub(crate) fn route(args: &[String]) -> Result<Vec<String>, String> {
    if args.is_empty() {
        return Ok(vec![]);
    }
    let load = || {
        let mut command = vec!["pi".to_owned()];
        crate::provider::argv_route::apply(Provider::Pi, &mut command)
            .map_err(|_| "Pi route: invalid configuration".to_string())?;
        Ok(command.split_off(1))
    };
    let route = ROUTE.with_borrow(|cell| match cell {
        Some(cell) => cell.get_or_init(load).clone(),
        None => load(),
    })?;
    check(&route, args)?;
    Ok(route)
}
