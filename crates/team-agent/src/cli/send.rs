//! Current CLI send admission and station dispatch.

use super::*;

mod resolve;

use resolve::logical_to_from_args;

pub(super) const SCOPE_ACTION: &str = "Send to your own team, or run team-agent send from the target team's leader terminal. Nothing was sent.";

/// Validate CLI addressing and dispatch through the current durable inbox path.
pub fn cmd_send(args: &SendArgs) -> Result<CmdResult, CliError> {
    cmd_send_framed(args, crate::direct_delivery::Framing::Framed, None)
}

pub(super) fn cmd_send_with_status(args: &SendArgs, statuses: &[String]) -> Result<CmdResult, CliError> {
    cmd_send_framed(args, crate::direct_delivery::Framing::Framed, Some(statuses))
}

pub fn cmd_send_bare(args: &SendArgs) -> Result<CmdResult, CliError> {
    crate::station::send::validate_bare_payload(&args.message.join(" ")).map_err(CliError::Usage)?;
    if args.sender.as_str() != "leader" && args.sender.display_name() != "operator" {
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
    let alias = args.to_leader.as_deref().map(read_host_leader_alias).transpose()?;
    let logical_to = logical_to_from_args(args, alias.as_ref().map(|_| "leader"))?;
    let content = args.message.join(" ");
    if content.is_empty() { return Err(CliError::Usage("empty_message: send requires a nonempty message".into())); }
    let (workspace, team) = alias.as_ref().map_or((&args.workspace, args.team.as_deref()),
        |entry| (&entry.workspace, Some(entry.team_key.as_str())));
    let authority = match args.sender.seat_team() {
        Some(team) => crate::station::send::Authority::Seat { sender: args.sender.as_str(), team },
        None => crate::station::send::Authority::Operator { sender: args.sender.display_name() },
    };
    let outcome = crate::station::send::execute_with_framing(crate::station::send::Request {
        workspace, team, to: &logical_to, content: &content,
        task_id: args.task.as_deref(), message_id: args.message_id.as_deref(),
        presentation: &args.presentation,
        mailbox: args.presentation.sink != crate::messaging::presentation::PresentationSink::Leader,
        envelope: None,
    }, authority, framing, crate::station::send::Options { report_status, ..Default::default() });
    let value = match outcome {
        Ok(value) if value["status"] == "refused" => return refused_outcome(args, workspace, team, value),
        Ok(value) => value,
        // Addressing refusals already carry a typed envelope above. Storage/I/O
        // errors must not be replaced by a second, unrelated name lookup.
        Err(error) if framing == crate::direct_delivery::Framing::Bare && error.starts_with("--bare") =>
            return Err(CliError::Usage(error)),
        Err(error) => return Err(CliError::Runtime(error)),
    };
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
            "ok" | "status" | "recipient" | "message_id" | "retry_allowed" => true,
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
            if value["retry_allowed"] != false {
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

fn refused_outcome(
    args: &SendArgs,
    workspace: &std::path::Path,
    team: Option<&str>,
    mut value: serde_json::Value,
) -> Result<CmdResult, CliError> {
    let mut first_error = None;
    for index in 0..value["invalid_details"].as_array().map_or(0, Vec::len) {
        let detail = &mut value["invalid_details"][index];
        if detail["reason"] == "peer_not_in_scope" {
            let message = format!("peer_not_in_scope: seat {} cannot send outside its team", args.sender.display_name());
            detail["message"] = json!(message);
            value["invalid_reasons"][index] = json!(message);
            if index == 0 {
                value["error"] = json!(message);
                value["message"] = json!(message);
                value["action"] = json!(SCOPE_ACTION);
                value["hint"] = json!(SCOPE_ACTION);
            }
            continue;
        }
        if matches!(detail["reason"].as_str(), Some("workspace_not_found" | "state_not_found")) { continue; }
        let raw = detail["target"].as_str().unwrap_or_default().to_string();
        if let Err(mut error) = crate::cli::named_address::resolve_name_for_cli(workspace, &raw, team) {
            if error.kind.as_str() != detail["reason"].as_str().unwrap_or_default() { continue; }
            resolve::adapt_positional_bare_error(args, &raw, &mut error);
            if let serde_json::Value::Object(fields) = error.to_json() {
                for (key, field) in fields {
                    detail[key] = field;
                }
            }
            if index == 0 { first_error = Some((raw, error)); }
        }
    }
    if let Some((raw, error)) = first_error {
        if !args.json {
            let (message, action) = error.human_guidance(&raw);
            return Err(CliError::AddressRefusal { audit: error.n38_message(), error: message, action });
        }
        if let serde_json::Value::Object(fields) = error.to_json() {
            for (key, field) in fields {
                value[key] = field;
            }
        }
    } else if !args.json {
        let message = value["error"].as_str().unwrap_or("recipient refused").to_string();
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
