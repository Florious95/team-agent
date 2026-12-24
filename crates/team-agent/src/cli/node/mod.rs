//! Route checked arguments before workspace selection. Only content is local.
mod client;
mod page;
pub(super) mod returns;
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
        Err(usage(format!("remote path must be absolute or start with ~/: {path}")))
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
    let local = crate::model::paths::canonical_run_workspace(cwd).map_err(|e| usage(e.to_string()))?;
    if command == "node" {
        return store::manage(&local, &tokens, as_json);
    }
    let name = option(&tokens, "--node").ok_or_else(|| usage("missing --node"))?.to_owned();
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
    let node = match store::lookup(&local, &name) {
        Ok(node) => node,
        Err(failure) => return Ok(failure.emit(&name, as_json, true)),
    };
    let unscoped = matches!(command, "models" | "leaders")
        || raw
        || command == "send" && option(&tokens, "--to-leader").is_some()
        || command == "restart" && directory.is_some();
    if !unscoped && option(&tokens, "--workspace").is_none() {
        let remote = node.workspace.ok_or_else(|| usage("provide a remote --workspace PATH"))?;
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
    let eligible = requests_return(operation, &tokens);
    let team = eligible.then(|| returns::leader(&local)).flatten();
    let recognized = team.is_some();
    let leader = team.and_then(|team| returns::identify(&local, team));
    let stopping = matches!(operation, "stop" | "stop-agent") && option(&tokens, "--dry-run").is_none();
    let mut argv = vec![command.to_owned()];
    if matches!(command, "team" | "agent") {
        argv.push(operation.to_owned());
    }
    argv.extend(tokens);
    let request = Request {
        node: name,
        argv,
        content_len: content.len(),
        reply: leader.as_ref().map(|l| Return { holder: l.holder.clone(), hold: false }),
    };
    let target = &node.ssh_target;
    let mut answer = None;
    let result = client::execute(target, &request, &content, &mut answer);
    let (_, _, args) = split(command, &request.argv[1..]);
    let ready = answer
        .as_ref()
        .filter(|a| a["status"] == "ready")
        .and_then(|a| serde_json::from_value::<Scope>(a.clone()).ok())
        .filter(Scope::valid);
    let mut receipt = Replies::default();
    let mut result = match result {
        Ok(output) => output,
        Err(failure) => {
            if let (Some(leader), Some(scope)) = (&leader, ready.as_ref()) {
                returns::activate(&local, leader, &request.node, target, scope, true);
            }
            return Ok(failure.emit(&request.node, as_json, true));
        }
    };
    if result.code == ExitCode::Ok && eligible {
        let manual = result.manual(&request.node, as_json);
        let unavailable = "The reply connection could not be started on this computer.";
        if let Some(leader) = &leader {
            let reason = answer.as_ref().and_then(|a| a["reason"].as_str());
            if let Some(scope) = ready.as_ref().filter(|_| manual.is_none()) {
                receipt.auto = returns::activate(&local, leader, &request.node, target, scope, false);
                if !receipt.auto {
                    receipt.command = Some(scope.command(&request.node));
                    receipt.note = Some(unavailable.into());
                }
            } else if operation != "send" {
                // A racing holder can win the compare-and-save after scope
                // was announced. Its manual receipt supersedes that offer.
                let conflict = ready.is_some() && manual.is_some();
                receipt.note = match reason {
                    Some("held_by_another") => takeover_note(&request.node, manual.as_ref(), args),
                    None if conflict => takeover_note(&request.node, manual.as_ref(), args),
                    Some("cursor_unreadable") => Some(
                        "The node mailbox position could not be read, so automatic replies were not set up."
                            .into(),
                    ),
                    None if answer.is_none() => Some(
                        "This node's team-agent does not support automatic replies. Upgrade it to use them."
                            .into(),
                    ),
                    _ => None,
                };
            }
        } else if recognized && operation != "send" {
            receipt.note = Some(unavailable.into());
        }
    }
    if result.code == ExitCode::Ok && stopping {
        let outcome = serde_json::from_slice::<Value>(&result.stdout).unwrap_or(Value::Null);
        let stopped = &outcome["scope"];
        let team = option(args, "--team").or_else(|| stopped["team"].as_str());
        if let Some(ws) = stopped["workspace"].as_str().or_else(|| option(args, "--workspace")) {
            if let Some(scope) = returns::drain(&local, target, ws, team, positions(args).next().is_none()) {
                let command = scope.command(&request.node);
                receipt.note =
                    Some(format!("Some replies may still be in the node mailbox. Read them with: {command}"));
                receipt.command = Some(command);
            }
        }
    }
    Ok(result.emit(&request.node, as_json, receipt))
}

fn takeover_note(node: &str, manual: Option<&Scope>, args: &[String]) -> Option<String> {
    let ws = manual.map(|s| s.workspace.as_str()).or_else(|| option(args, "--workspace"))?;
    let team = manual.map(|s| s.team.as_str()).or_else(|| option(args, "--team"))?;
    Some(format!("Replies already return to another leader. To take over, run: team-agent claim-leader --node {node} --workspace {} --team {} --confirm",
        super::shell_quote(ws),super::shell_quote(team)))
}

#[derive(Serialize, Deserialize)]
struct Request {
    node: String,
    argv: Vec<String>,
    content_len: usize,
    #[serde(rename = "return", skip_serializing_if = "Option::is_none")]
    reply: Option<Return>,
}

fn requests_return(op: &str, args: &[String]) -> bool {
    matches!(
        op,
        "start"
            | "restart"
            | "add"
            | "reset"
            | "clone"
            | "fork"
            | "reset-agent"
            | "clone-agent"
            | "fork-agent"
            | "claim-leader"
            | "send"
    ) && option(args, "--dry-run").is_none()
        && option(args, "--pane").is_none()
        && option(args, "--to-leader").is_none()
}

fn valid_holder(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(Serialize, Deserialize)]
struct Return {
    holder: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hold: bool,
}

#[derive(Default)]
struct Replies {
    auto: bool,
    command: Option<String>,
    note: Option<String>,
}

#[derive(Deserialize)]
struct Scope {
    workspace: String,
    team: String,
    after: String,
}

impl Scope {
    fn valid(&self) -> bool {
        self.workspace.starts_with('/')
            && !self.workspace.chars().any(char::is_control)
            && crate::model::paths::encode_scope_component(&self.team).is_ok()
            && page::position(&self.after)
    }

    fn command(&self, node: &str) -> String {
        format!(
            "team-agent inbox leader --node {node} --workspace {} --team {} --after {} --wait 600 --json",
            super::shell_quote(&self.workspace),
            super::shell_quote(&self.team),
            self.after
        )
    }

    // Older peers convey the position only in a manual receipt. Recognise
    // exactly that grammar, then rebuild it with the locally registered name.
    fn manual(text: &str) -> Option<Self> {
        let unquote = |s: &str| {
            s.strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .map_or_else(|| s.to_owned(), |s| s.replace("'\\''", "'"))
        };
        let (name, tail) =
            text.strip_prefix("team-agent inbox leader --node ")?.split_once(" --workspace ")?;
        let (tail, after) = tail.strip_suffix(" --wait 600 --json")?.rsplit_once(" --after ")?;
        let (workspace, team) = tail.rsplit_once(" --team ")?;
        let scope = Self { workspace: unquote(workspace), team: unquote(team), after: after.into() };
        (store::check_name(name).is_ok() && scope.valid() && text == scope.command(name)).then_some(scope)
    }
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
        Self { reason, error: error.into(), action: action.into(), message_id: None }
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
            format!("Resend the same message with --node {} --message-id {}.", request.node, shell_quote(id))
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
