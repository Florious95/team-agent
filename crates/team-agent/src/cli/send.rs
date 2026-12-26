//! Current CLI send admission and station dispatch.

use super::*;

mod resolve;

use resolve::logical_to_from_args;

/// Validate CLI addressing and dispatch through the current durable inbox path.
pub fn cmd_send(args: &SendArgs) -> Result<CmdResult, CliError> {
    cmd_send_framed(args, crate::direct_delivery::Framing::Framed, None)
}

pub(super) fn cmd_send_with_status(args: &SendArgs, statuses: &[String]) -> Result<CmdResult, CliError> {
    cmd_send_framed(args, crate::direct_delivery::Framing::Framed, Some(statuses))
}

pub fn cmd_send_bare(args: &SendArgs) -> Result<CmdResult, CliError> {
    crate::station::send::validate_bare_payload(&args.message.join(" ")).map_err(CliError::Usage)?;
    if args.sender.seat_scope().is_none() && args.sender.as_str() != "leader" && args.sender.display_name() != "operator" {
        return Err(CliError::Usage("--bare requires a trusted leader/operator".into()));
    }
    cmd_send_framed(args, crate::direct_delivery::Framing::Bare, None)
}

fn cmd_send_framed(args: &SendArgs, framing: crate::direct_delivery::Framing,
    report_status: Option<&[String]>) -> Result<CmdResult, CliError> {
    if args.pane.is_some() {
        if args.target.is_some() || args.targets.is_some() || args.to_name.is_some() || args.to_leader.is_some() {
            return Err(CliError::Usage("An agent name cannot be combined with --to-name/--pane/--to/--to-leader/--targets; choose one addressing mode".into()));
        }
        if args.message.join(" ").trim().is_empty() {
            return Err(CliError::Usage("Provide a task message; --pane cannot send an empty message".into()));
        }
        return Err(CliError::Usage(
            "raw pane delivery requires --socket".into(),
        ));
    }
    logical_to_from_args(args, args.to_leader.as_deref())?;
    let seat = args.sender.seat_scope();
    let alias = args.to_leader.as_deref().map(read_host_leader_alias).transpose()?;
    let logical_to = logical_to_from_args(args, alias.as_ref().map(|_| "leader"))?;
    let content = args.message.join(" ");
    if content.is_empty() { return Err(CliError::Usage("empty_message: send requires a nonempty message".into())); }
    let (workspace, team) = alias.as_ref().map_or((&args.workspace, args.team.as_deref()),
        |entry| (&entry.workspace, Some(entry.team_key.as_str())));
    let authority = match seat {
        Some((_, team)) => crate::station::send::Authority::Seat { sender: args.sender.as_str(), team },
        None => crate::station::send::Authority::Operator { sender: args.sender.display_name() },
    };
    let cursor = crate::state::node_owner::cursor(workspace, team);
    let outcome = crate::station::send::execute_with_framing(crate::station::send::Request {
        workspace, team, to: &logical_to, content: &content,
        task_id: args.task.as_deref(), message_id: args.message_id.as_deref(),
        presentation: &args.presentation,
        mailbox: args.presentation.sink != crate::messaging::presentation::PresentationSink::Leader,
        envelope: None,
    }, authority, framing, crate::station::send::Options {
        cli: true, cli_home: seat.map(|(workspace, _)| workspace), report_status, ..Default::default()
    });
    let mut value = match outcome {
        Ok(value) if value["status"] == "refused" => return refused_outcome(args, workspace, team, value),
        Ok(value) => value,
        // Addressing refusals already carry a typed envelope above. Storage/I/O
        // errors must not be replaced by a second, unrelated name lookup.
        Err(error) if framing == crate::direct_delivery::Framing::Bare && error.starts_with("--bare") =>
            return Err(CliError::Usage(error)),
        Err(error) => return Err(CliError::Runtime(error)),
    };
    if value["recipient"] != "leader" && alias.is_none() {
        crate::state::node_owner::replies(&mut value, workspace, team, cursor.as_deref(), false);
    }
    Ok(CmdResult::from_json(value, args.json))
}

/// Project the CLI result only after the station has counted every delivery.
pub(super) fn brief(value: &mut Value) {
    if value["status"] == "refused" {
        return;
    }
    if let Some(rows) = value.get_mut("results").and_then(Value::as_array_mut) {
        for row in rows {
            brief(row);
        }
        if let Some(fields) = value.as_object_mut() {
            fields.remove("messages");
        }
    } else if let Some(fields) = value.as_object_mut() {
        let binding_failed = fields.get("delivery_error").and_then(Value::as_str)
            .is_some_and(|error| error.starts_with("task_binding_failed:"));
        fields.retain(|key, field| match key.as_str() {
            "ok" | "status" | "recipient" | "message_id" | "retry_allowed" | "reply_command" | "reply_note" => true,
            "duplicate" => field == true,
            "submission" => binding_failed || !matches!(
                field.as_str(),
                Some("physical" | "accepted" | "not_attempted")
            ),
            "error"
            | "delivery_error"
            | "submission_state_error"
            | "session_observation_warning"
            | "action" => field.as_str().is_some_and(|s| !s.is_empty()),
            _ => false,
        });
    }
}

pub(super) fn human_brief(value: &Value) -> String {
    let mut line = human_delivery(value);
    if let Some(command) = value["reply_command"].as_str() {
        line.push_str(&format!("\nReplies: {command}"));
    }
    line
}

fn human_delivery(value: &Value) -> String {
    if let Some(rows) = value["results"].as_array() {
        let mut lines = vec![format!(
            "{}: {} sent, {} stored",
            value["status"].as_str().unwrap_or("batch"),
            value["sent"],
            value["stored"]
        )];
        lines.extend(rows.iter().map(human_brief));
        return lines.join("\n");
    }
    let recipient = value["recipient"].as_str().unwrap_or("recipient");
    let status = value["status"].as_str().unwrap_or("failed");
    let preposition = if status == "sent" { "to" } else { "for" };
    let mut line = format!("{status} {preposition} {recipient}");
    if let Some(id) = value["message_id"].as_str() {
        line.push_str(&format!(" message_id={id}"));
    }
    if value["duplicate"] == true {
        line.push_str(" (duplicate)");
    }
    if value["ok"] == false {
        line.push_str(" (failed)");
    }
    if let Some(error) = value["delivery_error"].as_str() {
        if value["submission"].is_null() || value["submission"] == "not_attempted" {
            line.push_str(&format!(
                "\nstored in inbox only — NOT delivered live: {error}"
            ));
            if value["retry_allowed"] != false && value["action"].as_str().is_none_or(str::is_empty) {
                line.push_str(&format!("\nNext Action: check {recipient}'s status, then start it if stopped and explicitly resend if still needed."));
            }
        } else {
            line.push_str(&format!("\ndelivery_error: {error}"));
        }
    }
    for key in [
        "error",
        "submission",
        "submission_state_error",
        "session_observation_warning",
        "action",
    ] {
        if let Some(text) = value[key].as_str() {
            line.push_str(&format!("\n{key}: {text}"));
        }
    }
    if value["retry_allowed"] == false || (!value["submission"].is_null() && value["submission"] != "not_attempted") {
        line.push_str("\nDo not resend.");
    }
    line
}

pub(super) fn resolve_caller(
    cwd: &Path,
    destination: &Path,
    readonly: bool,
) -> Result<(PathBuf, crate::state::caller::Caller), CliError> {
    let resolve = |path: &Path| crate::state::caller::resolve_sender(path, readonly)
        .map_err(|e| CliError::Usage(e.into()));
    let mut source = crate::model::paths::canonical_run_workspace(cwd)
        .map_err(|e| CliError::Usage(e.to_string()))?;
    let mut caller = resolve(&source)?;
    if let Some(home) = caller.other_worker_workspace.take() {
        // The terminal session locates the membership record, not the destination.
        source = home;
        caller = resolve(&source)?;
    } else if caller.member.is_none() && caller.leaders.is_empty() && source != destination {
        source = destination.to_owned();
        caller = resolve(&source)?;
    }
    Ok((source, caller))
}

/// Check the same caller as send, without addressing a recipient or rebinding Pi.
pub(super) fn probe_scope(workspace: &Path) -> Result<(), (&'static str, String)> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| workspace.to_owned());
    resolve_caller(&cwd, workspace, true)
        .map(|_| ())
        .map_err(|_| (crate::state::caller::CONFLICT, "Retry from the actual caller terminal".into()))
}

fn refused_outcome(
    args: &SendArgs,
    workspace: &std::path::Path,
    team: Option<&str>,
    mut value: serde_json::Value,
) -> Result<CmdResult, CliError> {
    // Only a bare name in the member's own workspace has an implicit team.
    let team = team.or_else(|| {
        let (home, bound) = args.sender.seat_scope()?;
        let target = crate::model::paths::canonical_run_workspace(workspace).ok()?;
        (target == home || target.canonicalize().ok().zip(home.canonicalize().ok())
            .is_some_and(|(a, b)| a == b)).then_some(bound)
    });
    let mut first_error = None;
    for (index, detail) in value["invalid_details"].as_array_mut().into_iter().flatten().enumerate() {
        if detail["candidates"][0]["command"].is_string() {
            continue;
        }
        let raw = detail["target"].as_str().unwrap_or_default().to_string();
        if let Err(mut error) = super::named_address::resolve_name_for_cli(workspace, &raw, team) {
            if error.kind.as_str() != detail["reason"].as_str().unwrap_or_default() { continue; }
            // A bare diagnostic must not erase the selected directory's suggestions.
            if error.candidates.is_empty() && detail["candidates"].as_array().is_some_and(|v| !v.is_empty()) {
                continue;
            }
            resolve::adapt_positional_bare_error(args, &raw, &mut error);
            if let serde_json::Value::Object(fields) = error.to_json() {
                for (key, field) in fields {
                    detail[key] = field;
                }
            }
            if index == 0 { first_error = Some((raw, error)); }
        }
    }
    if !args.json && value["candidates"][0]["command"].is_string() {
        let mut result = CmdResult::human(format!(
            "error: {}\n{}\nNothing was sent.",
            value["error"].as_str().unwrap_or_default(),
            value["action"].as_str().unwrap_or_default(),
        ));
        result.exit = ExitCode::Error;
        return Ok(result);
    }
    if let Some((raw, error)) = first_error {
        if !args.json {
            let (mut message, action) = error.human_guidance(&raw);
            if !action.contains("Nothing was sent") {
                message.push_str("\nNothing was sent.");
            }
            return Err(CliError::AddressRefusal { audit: error.n38_message(), error: message, action });
        }
        if let serde_json::Value::Object(fields) = error.to_json() {
            for (key, field) in fields {
                value[key] = field;
            }
        }
    } else if !args.json {
        let message = format!("{}\nNothing was sent.", value["error"].as_str().unwrap_or("recipient refused"));
        let action = value["action"].as_str().unwrap_or_default().to_string();
        return Err(CliError::AddressRefusal {
            audit: format!("Error: {}: {message}\nAction: {action}\nLog: no targets attempted", value["reason"].as_str().unwrap_or("refused")),
            error: message,
            action,
        });
    }
    Ok(CmdResult::from_json(value, args.json))
}

fn read_host_leader_alias(name: &str) -> Result<crate::leader::registry::LeaderRegistryEntry, CliError> {
    let mut candidates = crate::leader::registry::snapshots().into_iter()
        .filter(|entry| entry.delivery_name == name || entry.qualified_name == name
            || entry.stable_qualified_name == name || entry.aliases.iter().any(|alias| alias == name));
    match (candidates.next(), candidates.next()) {
        (Some(entry), None) => {
            #[cfg(unix)]
            if let Ok(directory) = crate::direct_delivery::directory(&entry.workspace, Some(&entry.team_key)) {
                let receiver = &directory.state["leader_receiver"];
                if receiver.get("host").is_some() && !crate::leader::start::rpc::process::live(&entry.workspace,receiver){
                    return Err(CliError::Runtime("leader conversation is unverified; nothing was sent".into()))
                }
                if crate::structured::managed(receiver) && receiver.get("host").is_none()
                    && (receiver["owner_epoch"] != entry.owner_epoch
                        || crate::pi_rpc::probe(&entry.workspace, &entry.team_key, "leader").is_err())
                {
                    return Err(CliError::Runtime("leader Pi RPC binding is unverified; nothing was sent".into()));
                }
            }
            Ok(entry)
        }
        _ => Err(CliError::Runtime(format!(
            "leader name is unknown or ambiguous: {name}; refused, nothing was sent. List attached leader names with team-agent leaders; to leave the message for later, resend with --mailbox and read it with team-agent inbox leader"
        ))),
    }
}
