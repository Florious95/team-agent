//! Route checked arguments before workspace selection. Only content is local.
mod client;
mod serve;
mod store;

use super::{arguments, emit, CliError, ExitCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

pub(super) use serve::serve;
const PROTOCOL: &str = "1";
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(super) const HELP: &str =
    "--node NAME runs on the remote host. Paths are remote; message and role content files are local.";
pub(super) fn accepts(command: &str) -> bool {
    matches!(
        command,
        "start"
            | "stop"
            | "restart"
            | "team"
            | "agent"
            | "send"
            | "schedule"
            | "status"
            | "inbox"
            | "locate"
            | "leaders"
            | "doctor"
            | "approvals"
            | "profile"
            | "claim-leader"
            | "models"
            | "migrate"
            | "add-agent"
            | "start-agent"
            | "stop-agent"
            | "reset-agent"
            | "clone-agent"
            | "fork-agent"
            | "remove-agent"
    )
}

pub(super) fn routed(command: &str, args: &[String]) -> bool {
    command == "node" || accepts(command) && arguments::has_flag(command, args, "--node")
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::Usage(message.into())
}

// Only inspect the normalized tokens emitted by arguments::parse. In particular
// a payload that starts with -- is still part of a single --key=value token.
fn option<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().take_while(|s| *s != "--").find_map(|s| {
        let (key, value) = s.split_once('=').unwrap_or((s, ""));
        (key == flag).then_some(value)
    })
}

fn positions(args: &[String]) -> impl Iterator<Item = usize> + '_ {
    let mut literal = false;
    args.iter().enumerate().filter_map(move |(i, token)| {
        let positional = literal || !token.starts_with("--");
        literal |= token == "--";
        positional.then_some(i)
    })
}

fn remote_path(path: &str) -> bool {
    path.starts_with('/') || path.starts_with("~/")
}

fn check_path(path: &str) -> Result<(), CliError> {
    if remote_path(path) {
        Ok(())
    } else {
        Err(usage(format!(
            "remote path must be absolute or start with ~/: {path}"
        )))
    }
}

fn positional_path(command: &str, operation: &str, args: &[String]) -> Option<usize> {
    let i = positions(args).next()?;
    let path = &args[i];
    (command == "doctor"
        || command == "team" && operation == "start"
        || matches!(operation, "start" | "restart") && emit::explicit_path(path))
    .then_some(i)
}

fn split<'a>(command: &'a str, args: &'a [String]) -> (&'a str, &'a str, &'a [String]) {
    let (operation, tail) = match (command, args) {
        ("agent" | "team", [sub, rest @ ..]) => (sub.as_str(), rest),
        _ => (super::intent::canonical_start_command(command), args),
    };
    let schema = match operation {
        "add" | "start" => "intent-start",
        "restart" => "intent-restart",
        "stop" => "intent-stop",
        "remove" => "remove-agent",
        "reset" => "reset-agent",
        "fork" => "fork-agent",
        "clone" => "clone-agent",
        op => op,
    };
    (operation, schema, tail)
}

pub(super) fn dispatch(command: &str, args: &[String], cwd: &Path) -> Result<ExitCode, CliError> {
    let (operation, schema, tail) = split(command, args);
    let checked = arguments::parse(schema, tail)?;
    if checked.help {
        println!("{}", emit::command_help(Some(command)));
        return Ok(ExitCode::Ok);
    }
    let mut tokens = checked.tokens;
    let as_json = option(&tokens, "--json").is_some();
    if command == "node" {
        return store::manage(&tokens, as_json);
    }
    let name = option(&tokens, "--node")
        .ok_or_else(|| usage("missing --node"))?
        .to_owned();
    store::check_name(&name)?;
    if let Some(i) = tokens.iter().position(|s| s.starts_with("--node=")) {
        tokens.remove(i);
    }
    if command == "claim-leader" && option(&tokens, "--team").is_none() {
        return Err(usage("claim-leader --node requires --team"));
    }
    let directory = positional_path(command, operation, &tokens);
    if let Some(i) = directory {
        check_path(&tokens[i])?;
    }
    for flag in ["--workspace", "--from"] {
        if let Some(value) = option(&tokens, flag) {
            check_path(value)?;
        }
    }
    let raw = command == "send" && option(&tokens, "--pane").is_some();
    if command == "send" {
        let socket = option(&tokens, "--socket").is_some();
        if raw && !socket {
            return Err(usage("raw pane delivery requires --socket"));
        }
        if !raw && (socket || option(&tokens, "--dialect").is_some()) {
            return Err(usage("raw send requires --pane"));
        }
        if raw && option(&tokens, "--mailbox").is_some() {
            return Err(usage("raw send conflicts with --mailbox"));
        }
    }
    let node = match store::lookup(&name) {
        Ok(node) => node,
        Err(failure) => return Ok(failure.emit(&name, as_json, true)),
    };
    let unscoped = matches!(command, "models" | "leaders")
        || raw
        || command == "send" && option(&tokens, "--to-leader").is_some()
        || command == "restart" && directory.is_some();
    if !unscoped && option(&tokens, "--workspace").is_none() {
        let remote = node
            .workspace
            .ok_or_else(|| usage("provide a remote --workspace PATH"))?;
        tokens.insert(0, format!("--workspace={remote}"));
    }
    let mut content = String::new();
    if command == "send" {
        let message = emit::node_message(&tokens, cwd)?;
        if option(&tokens, "--file").is_some() || option(&tokens, "--stdin").is_some() {
            content = message;
        }
        if !raw && option(&tokens, "--message-id").is_none() {
            tokens.insert(0, format!("--message-id={}", client::nonce()));
        }
    } else if let Some(path) = option(&tokens, "--role-file") {
        let path = cwd.join(path);
        if !path.is_file() {
            return Err(usage("--role-file must be an existing regular file"));
        }
        content =
            std::fs::read_to_string(path).map_err(|e| usage(format!("cannot read --role-file: {e}")))?;
        if content.trim().is_empty() || content.contains('\0') {
            return Err(usage("invalid --role-file"));
        }
    }
    let mut argv = vec![command.to_owned()];
    if matches!(command, "team" | "agent") {
        argv.push(operation.to_owned());
    }
    argv.extend(tokens);
    let request = Request {
        node: name,
        argv,
        content_len: content.len(),
    };
    Ok(match client::execute(&node.ssh_target, &request, &content) {
        Ok(result) => result.emit(&request.node, as_json),
        Err(failure) => failure.emit(&request.node, as_json, true),
    })
}

#[derive(Serialize, Deserialize)]
struct Request {
    node: String,
    argv: Vec<String>,
    content_len: usize,
}

struct Failure {
    reason: &'static str,
    error: String,
    action: String,
    message_id: Option<String>,
}

fn note(name: &str) -> String {
    format!("Add --node {name} to follow-up commands.")
}

impl Failure {
    fn new(reason: &'static str, error: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            reason,
            error: error.into(),
            action: action.into(),
            message_id: None,
        }
    }

    fn unknown(request: &Request) -> Self {
        use super::shell_quote;
        let (op, _, args) = split(&request.argv[0], &request.argv[1..]);
        let id = option(args, "--message-id").filter(|_| op == "send" && option(args, "--pane").is_none());
        let readonly = matches!(op, "status" | "locate" | "models" | "inbox" | "approvals")
            || op == "leaders" && option(args, "--prune").is_none()
            || op == "doctor"
                && ["--fix", "--cleanup-orphans", "--fix-schema"]
                    .iter()
                    .all(|flag| option(args, flag).is_none())
            || matches!(op, "schedule" | "profile")
                && positions(args).next().is_some_and(|i| args[i] == "list")
            || option(args, "--dry-run").is_some();
        let action = if let Some(id) = id {
            format!(
                "Resend the same message with --node {} --message-id {}.",
                request.node,
                shell_quote(id)
            )
        } else if readonly {
            format!("You can safely rerun this query with --node {}.", request.node)
        } else {
            let mut status = format!("team-agent status --node {}", request.node);
            for flag in ["--workspace", "--team"] {
                if let Some(v) = option(args, flag) {
                    status.push_str(&format!(" {flag} {}", shell_quote(v)));
                }
            }
            format!("Check {status} before deciding whether to retry.")
        };
        let mut failure = Self::new("node_outcome_unknown", "The outcome is unknown.", action);
        failure.message_id = id.map(str::to_owned);
        failure
    }

    fn emit(mut self, name: &str, as_json: bool, routed: bool) -> ExitCode {
        if self.reason != "node_outcome_unknown" {
            self.error.push_str(" Nothing was done.");
        }
        if as_json {
            let mut value = json!({});
            if self.reason != "node_config_invalid" {
                value["node"] = json!(name);
            }
            if routed {
                value["node_note"] = json!(note(name));
            }
            value["ok"] = Value::Bool(false);
            value["reason"] = json!(self.reason);
            value["error"] = json!(self.error);
            value["action"] = json!(self.action);
            if let Some(id) = self.message_id {
                value["message_id"] = json!(id);
            }
            println!("{value}");
        } else {
            eprintln!("error: {}: {}\naction: {}", self.reason, self.error, self.action);
        }
        ExitCode::Error
    }
}
