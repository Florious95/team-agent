//! Shared CLI/MCP send semantics. Durable storage precedes optional physical delivery.
use crate::cli::named_address::{resolve_name_for_cli_scoped, NamedAddressError};
use crate::direct_delivery::{AddressError, Framing};
use crate::messaging::presentation::{PresentationRequest, PresentationSink};
use crate::messaging::receipt::{Delivery, Diagnostic, ReceiptWire, Refusal, RefusedTarget, ReportFields, SendReceipt, SubmissionPhase};
use serde::{Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Copy)]
pub enum Authority<'a> {
    Operator { sender: &'a str },
    Seat { sender: &'a str, team: &'a str },
}
impl<'a> Authority<'a> {
    fn sender(self) -> &'a str {
        match self {
            Self::Operator { sender } | Self::Seat { sender, .. } => sender,
        }
    }
}

pub struct Request<'a> {
    pub workspace: &'a Path,
    pub team: Option<&'a str>,
    /// One recipient, a comma-separated fanout, `*`, or an operator team/seat address.
    pub to: &'a str,
    pub content: &'a str,
    pub task_id: Option<&'a str>,
    pub message_id: Option<&'a str>,
    pub presentation: &'a PresentationRequest,
    pub mailbox: bool,
    pub envelope: Option<&'a Value>,
}

impl ReportFields for Request<'_> {
    fn write_report<M: serde::ser::SerializeMap>(&self, wire: &mut M) -> Result<(), M::Error> {
        if let Some(envelope) = self.envelope {
            wire.serialize_entry("task_id", &envelope["task_id"])?;
            wire.serialize_entry("agent_id", &envelope["agent_id"])?;
            wire.serialize_entry("presentation", self.presentation)?;
        }
        Ok(())
    }
}

struct AddressRefusal<'a> {
    target: &'a str,
    error: AddressError,
    requested_team: Option<String>,
    available_team_keys: Vec<String>,
    legacy: Option<NamedAddressError>,
}
impl RefusedTarget for AddressRefusal<'_> {
    fn target(&self) -> &str { self.target }
    fn reason(&self) -> &str { self.legacy.as_ref().map_or(self.error.code, |e| e.kind.as_str()) }
    fn message(&self) -> &str { self.legacy.as_ref().map_or(&self.error.message, |e| &e.message) }
}
impl Serialize for AddressRefusal<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut detail = json!({"target":self.target,"requested_name":self.target,"reason":self.reason(),"error_code":self.reason(),
            "message":self.message(),"candidates":self.error.candidates,"requested_team":self.requested_team,
            "available_team_keys":self.available_team_keys});
        if let Some(action) = &self.error.leader_action {
            detail["error"] = json!(self.error.message);
            detail["action"] = json!(action);
            detail["log"] = json!("");
        }
        let Some(legacy) = &self.legacy else { return detail.serialize(serializer) };
        let mut fields = legacy.to_json();
        for (key, value) in detail.as_object().unwrap() {
            fields.as_object_mut().unwrap().entry(key.clone()).or_insert_with(|| value.clone());
        }
        fields.serialize(serializer)
    }
}

/// Escape terminal control bytes only in the live presentation. The inbox retains
/// the original string and envelope, including every newline and unknown field.
pub fn render(sender: &str, content: &str, message_id: &str, result: bool) -> String {
    render_with_body(sender, content, message_id, result).0
}

fn render_with_body(sender: &str, content: &str, message_id: &str, result: bool) -> (String, usize) {
    const MAX: usize = 65_536;
    let kind = if result { "result" } else { "message" };
    let mut text = format!("Team Agent {kind} from {sender}:\n\n").replace('\u{001b}', "␛");
    let mut body_at = text.len();
    text.push_str(&content.replace('\u{001b}', "␛"));
    if text.len() > MAX {
        let notice = format!("\n[truncated; full message {message_id} is stored in inbox]\n")
            .replace('\u{001b}', "␛");
        // An ID can exceed the entire frame. Keep the inbox pointer rather
        // than printing a partial ID that might name a different message.
        let notice = if notice.len() > MAX.saturating_sub(body_at) {
            "\n[truncated; full message is stored in inbox]\n"
        } else {
            &notice
        };
        text.truncate(text.floor_char_boundary(MAX - notice.len()));
        body_at = body_at.min(text.len());
        text.push_str(notice);
    }
    (text, body_at)
}

fn same_workspace(left: &Path, right: &Path) -> bool {
    left == right || left.canonicalize().ok().zip(right.canonicalize().ok())
        .is_some_and(|(left, right)| left == right)
}

// Provenance is presentation data, never delivery authority.
fn message_source(authority: Authority<'_>, workspace: &Path) -> (String, Option<(std::path::PathBuf, String)>) {
    match authority {
        Authority::Seat { sender, team } => (
            sender.to_string(),
            Some((workspace.to_path_buf(), team.to_string())),
        ),
        Authority::Operator { sender } => match crate::messaging::parse_logical_address(sender) {
            Ok(crate::messaging::LogicalAddress {
                workspace: Some(workspace),
                target: crate::messaging::LogicalAddressTarget::TeamEntity { team, entity },
            }) => (entity, Some((workspace, team))),
            _ => (sender.to_string(), None),
        },
    }
}

pub(crate) fn sender_label(sender: &str, origin: Option<(&Path, &str)>, workspace: &Path, team: Option<&str>) -> String {
    let Some((source_workspace, source_team)) = origin else { return sender.to_string() };
    let sender = sender.rsplit('/').next().unwrap_or(sender);
    if !same_workspace(source_workspace, workspace) {
        let short = source_workspace.file_name().unwrap_or(source_workspace.as_os_str()).to_string_lossy();
        format!("{sender} of team {source_team} in {short}")
    } else if team != Some(source_team) {
        format!("{sender} of team {source_team}")
    } else {
        sender.to_string()
    }
}

fn sender_in_directory(authority: Authority<'_>, directory: &crate::direct_delivery::Directory) -> String {
    // An unbound terminal has no seat to exclude from a broadcast.
    if matches!(authority, Authority::Operator { sender: "operator" }) { return String::new(); }
    match crate::messaging::parse_logical_address(authority.sender()) {
        Ok(crate::messaging::LogicalAddress {
            workspace: Some(workspace),
            target: crate::messaging::LogicalAddressTarget::TeamEntity { team, entity },
            ..
        }) if directory.team.as_deref() == Some(team.as_str())
            && crate::model::paths::canonical_run_workspace(&workspace)
                .is_ok_and(|workspace| same_workspace(&workspace, &directory.workspace)) => entity,
        _ => authority.sender().to_string(),
    }
}

pub fn validate_bare_payload(content: &str) -> Result<(), String> {
    if content.trim().is_empty() || content.len() > 512
        || content.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        return Err("--bare requires a nonblank single line of at most 512 UTF-8 bytes without control characters".into());
    }
    if content.split_whitespace().next().is_some_and(|word| word.eq_ignore_ascii_case("/exit") || word.eq_ignore_ascii_case("/quit")) {
        return Err("--bare refuses lifecycle exit commands; use team-agent stop <agent>".into());
    }
    Ok(())
}

pub fn execute(req: Request<'_>, authority: Authority<'_>) -> Result<Value, String> {
    execute_with_framing(req, authority, Framing::Framed, Options::default())
}

#[derive(Default)]
pub(crate) struct Options<'a> {
    pub(crate) cli: bool,
    /// Only a CLI member can select a different role. MCP stays on its captured binding.
    pub(crate) cli_home: Option<&'a Path>,
    pub(crate) report_status: Option<&'a [String]>,
    pub(crate) report: Option<super::task_context::Report>,
    pub(crate) followup_notice: bool,
}

pub(crate) fn execute_with_framing(req: Request<'_>, authority: Authority<'_>, framing: Framing,
    mut options: Options<'_>) -> Result<Value, String> {
    if framing == Framing::Bare {
        validate_bare_payload(req.content)?;
        if options.cli_home.is_none() && !matches!(authority, Authority::Operator { sender }
            if sender == "operator" || message_source(authority, req.workspace).0 == "leader") {
            return Err("--bare requires a trusted leader/operator".into());
        }
        if req.mailbox || req.task_id.is_some() || req.envelope.is_some() || req.presentation != &PresentationRequest::default() {
            return Err("--bare cannot be combined with mailbox, task, or presentation routing".into());
        }
        if req.to.contains(',') || req.to.trim() == "*" {
            return Err("--bare requires exactly one live worker".into());
        }
    }
    let presentation = serde_json::to_value(req.presentation).map_err(|e| e.to_string())?;
    if req.envelope.is_some() {
        if let Some(error) = crate::messaging::presentation::normalize_report_presentation(Some(&presentation)).1 {
            return Err(error);
        }
    } else {
        crate::messaging::presentation::normalize_send_presentation(None, Some(&presentation))?;
    }
    let bound_team = match authority {
        Authority::Seat { team, .. } => Some(team),
        _ => None,
    };
    let cli_member = options.cli_home.zip(bound_team);
    let fixed_team = bound_team.filter(|_| cli_member.is_none());
    let selected = req.team.or(fixed_team);
    let authorized = fixed_team
        .map(|team| crate::direct_delivery::directory(req.workspace, Some(team)))
        .transpose()?;
    let scope_check = authorized.as_ref().map_or(Ok(()), |bound| {
        crate::direct_delivery::directory_with_reason(req.workspace, selected).and_then(|directory| {
            if directory.team == bound.team { Ok(()) }
            else { Err(AddressError::new("peer_not_in_scope", "seat cannot widen team scope")) }
        })
    });
    let addresses: Vec<_> = req.to.split(',').map(str::trim).collect();
    let mut batch = addresses.len() > 1;
    let mut admitted = Vec::new();
    let mut invalid = Vec::new();
    let mut not_attempted = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Admission is read-only and completes for the entire request before cleanup,
    // inbox append or physical submission. Never resolve an address again later.
    for address in addresses {
        let mut diagnostic_team = authorized.as_ref().and_then(|bound| bound.team.clone());
        let outcome = (|| {
            let parsed = crate::messaging::parse_logical_address(address).map_err(|e| AddressError::new(
                if req.to.trim().is_empty() { "empty_target_list" } else { "name_invalid" }, e))?;
            let team = if parsed.workspace.is_some() { None } else { selected };
            let workspace = parsed.workspace.as_deref().unwrap_or(req.workspace);
            if let Some(bound) = &authorized {
                if !same_workspace(&crate::model::paths::canonical_run_workspace(workspace)
                    .map_err(|e| AddressError::new("internal_runtime_error", e.to_string()))?, &bound.workspace) {
                    return Err(AddressError::new("peer_not_in_scope", "seat cannot widen workspace scope"));
                }
            }
            // Workspace authority precedes team diagnostics, including a bad selected team.
            scope_check.clone()?;
            let (team, recipient) = match &parsed.target {
                crate::messaging::LogicalAddressTarget::Worker(agent) => (team, agent.clone()),
                crate::messaging::LogicalAddressTarget::TeamEntity { team, entity } =>
                    (Some(team.as_str()), entity.clone()),
                crate::messaging::LogicalAddressTarget::SessionWindow { .. } =>
                    return Err(AddressError::new("name_invalid", "terminal-window addressing is unsupported")),
            };
            let (directory, leads, offline) = if let Some((home, member_team)) = cli_member {
                let (directory, leads, offline) = crate::direct_delivery::member_directory(home, member_team, workspace, team, &recipient)?;
                diagnostic_team.clone_from(&directory.team);
                (directory, leads, offline)
            } else if options.cli {
                let origin = (team.is_none() && parsed.workspace.is_some() && recipient == "leader")
                    .then(|| message_source(authority, req.workspace).1).flatten()
                    .filter(|(home, _)| same_workspace(home, workspace));
                let team = team.or_else(|| origin.as_ref().map(|(_, key)| key.as_str()));
                let (directory, offline) = crate::direct_delivery::cli_directory(workspace, team, &recipient)?;
                (directory, false, offline)
            } else {
                (crate::direct_delivery::directory_for_recipient(workspace, team, &recipient)?, false, false)
            };
            if authorized.as_ref().is_some_and(|bound| directory.team != bound.team) {
                return Err(AddressError::new("peer_not_in_scope", "seat cannot widen team scope"));
            }
            // Pin the signature with this directory. A same-named seat in a different
            // team or workspace is neither a self target nor excluded from a broadcast.
            let leads = leads || crate::state::node_owner::caller().is_some()
                && crate::state::node_owner::is_node(&directory.state["team_owner"]);
            let authority = if leads { Authority::Operator { sender: "leader" } } else { authority };
            let broadcast = recipient == "*";
            let sender = if cli_member.is_some_and(|(home, team)| {
                directory.team.as_deref() != Some(team) || !same_workspace(home, &directory.workspace)
            }) { String::new() } else { sender_in_directory(authority, &directory) };
            let recipients = if broadcast {
                directory.agents().into_iter().filter(|id| id != &sender).collect()
            } else { vec![recipient] };
            if recipients.is_empty() { return Err(AddressError::new("empty_target_list", "no eligible recipients")); }
            for recipient in &recipients {
                if recipient != "leader" && directory.state.get("agents").and_then(|agents| agents.get(recipient)).is_none() {
                    use crate::model::name_similarity::{rank, Candidate};
                    let mut error = AddressError::new("name_not_resolvable", format!("recipient {recipient:?} is not resolvable"));
                    let peers: Vec<_> = directory.agents().into_iter()
                        .filter(|id| id != &sender)
                        .map(|id| Candidate { match_key: id.clone(), stable_key: id.clone(), payload: id }).collect();
                    error.candidates = rank(recipient, &peers).into_iter().map(|id| {
                        let name = directory.team.as_ref().map_or_else(|| id.clone(), |team| format!("{team}/{id}"));
                        let name = if parsed.workspace.is_some() { format!("{}::{name}", directory.workspace.display()) } else { name };
                        json!({"name":name,"team_key":directory.team,"agent_id":id,"advisory":true})
                    }).collect();
                    return Err(error);
                }
                // An unbound operator's default label is not a seat identity.
                // report_result routes implicitly to the leader, rather than
                // accepting an explicit user-selected self target.
                #[cfg(unix)]
                if recipient == "leader" && !leads && !req.mailbox && req.envelope.is_none()
                    && !crate::state::node_owner::is_node(&directory.state["leader_receiver"]) {
                    let r = &directory.state["leader_receiver"];
                    if crate::structured::managed(r)
                        && crate::leader::start::rpc::process::native(r, &crate::state::caller::ancestors())
                    {
                        return Err(AddressError::new("self_target", "same native conversation"));
                    }
                }
                let implicit_target = broadcast || req.envelope.is_some() && recipient == "leader";
                if !implicit_target && recipient == &sender
                    && !matches!(authority, Authority::Operator { sender }
                        if sender == "operator" || message_source(authority, req.workspace).0 == "leader") {
                    return Err(AddressError::new("self_target", "explicit self target"));
                }
            }
            Ok((directory, recipients, broadcast, authority, offline))
        })();
        match outcome {
            Ok((directory, mut recipients, broadcast, signature, offline)) => {
                batch |= broadcast;
                let workspace_key = directory.workspace.canonicalize().unwrap_or_else(|_| directory.workspace.clone());
                recipients.retain(|recipient| seen.insert((workspace_key.clone(), directory.team.clone(), recipient.clone())));
                not_attempted.extend(recipients.iter().map(|recipient| if broadcast { recipient.clone() } else { address.to_string() }));
                admitted.push((workspace_key, directory, recipients, signature, offline));
            }
            Err(mut error) => {
                if let Some(bound) = &authorized {
                    error.candidates.retain(|candidate| candidate["team_key"].as_str() == bound.team.as_deref());
                }
                let mut seen_teams = std::collections::HashSet::new();
                let available = error.candidates.iter().filter_map(|candidate| candidate["team_key"].as_str())
                    .filter(|key| seen_teams.insert(*key)).map(str::to_owned).collect();
                let mut requested_team = None;
                if matches!(error.code, "team_key_not_found" | "name_ambiguous") {
                    if let Ok(parsed) = crate::messaging::parse_logical_address(address) {
                        let entity = match parsed.target {
                            crate::messaging::LogicalAddressTarget::TeamEntity { team, entity } => { requested_team = Some(team); entity },
                            crate::messaging::LogicalAddressTarget::Worker(entity) => {
                                if error.leader_action.is_none() { requested_team = selected.map(str::to_string); }
                                entity
                            },
                            _ => String::new(),
                        };
                        if error.code == "team_key_not_found" {
                            use crate::model::name_similarity::{rank, Candidate};
                            let teams: Vec<_> = error.candidates.into_iter().map(|value| {
                                let key = value["team_key"].as_str().unwrap_or("").to_string();
                                Candidate { match_key: key.clone(), stable_key: key, payload: value }
                            }).collect();
                            error.candidates = rank(requested_team.as_deref().unwrap_or(""), &teams);
                        }
                        for candidate in &mut error.candidates {
                            let name = format!("{}/{entity}", candidate["team_key"].as_str().unwrap_or(""));
                            candidate["name"] = json!(parsed.workspace.as_ref().map_or_else(|| name.clone(), |workspace| format!("{}::{name}", workspace.display())));
                            candidate["agent_id"] = json!(entity);
                        }
                    }
                }
                if error.code != "name_ambiguous" {
                    if let Some(name) = error.candidates.first().and_then(|candidate| candidate["name"].as_str()) {
                        error.message.push_str(&format!("; did you mean {name:?}?"));
                    }
                }
                let mut legacy_diagnostic = None;
                if error.leader_action.is_none()
                    && matches!(error.code, "name_not_resolvable" | "name_invalid" | "name_ambiguous" | "team_key_not_found") {
                    // Preserve the pre-batch refusal contract, never the resolver's route.
                    if let Err(mut legacy) = resolve_name_for_cli_scoped(
                        req.workspace, address, selected.or(diagnostic_team.as_deref()), diagnostic_team.as_deref(),
                    ) {
                        let code = legacy.kind.as_str();
                        if code == error.code || (error.code == "team_key_not_found" && code == "name_not_resolvable") {
                            if authorized.is_none() && legacy.candidates.is_empty() && !error.candidates.is_empty() {
                                legacy.candidates.clone_from(&error.candidates);
                            }
                            legacy_diagnostic = Some(legacy);
                        }
                    }
                }
                invalid.push(AddressRefusal { target: address, error, requested_team,
                    available_team_keys: available, legacy: legacy_diagnostic });
            }
        }
    }
    if let Some(refusal) = Refusal::from_invalid(&invalid, &not_attempted) { return Ok(json!(refusal)); }
    if framing == Framing::Bare && admitted.iter().any(|(_, _, _, signer, _)| matches!(signer, Authority::Seat { .. })) {
        return Err("--bare requires a trusted leader/operator".into());
    }
    if framing == Framing::Bare && admitted.iter().map(|(_, _, recipients, _, _)| recipients.len()).sum::<usize>() != 1 {
        return Err("--bare requires exactly one live worker".into());
    }
    // Retire each admitted workspace once before any durable append.
    let mut bare_checks = std::collections::HashMap::<_, Result<(), String>>::new();
    for (key, directory, recipients, _, _) in &admitted {
        let Some(first) = recipients.first() else { continue };
        bare_checks.entry(key).or_insert_with(|| {
            if framing == Framing::Bare {
                if first == "leader" { return Err("--bare requires a non-leader worker".into()); }
                #[cfg(unix)]
                if crate::structured::managed(crate::structured::row(&directory.state, first)) {
                    return Err("--bare is not supported for structured seats".into());
                }
                let endpoint = directory.endpoint(first)?;
                crate::direct_delivery::validate_bare_dialect(&endpoint.dialect)?;
                #[cfg(unix)]
                if crate::direct_delivery::pi_pane::is_pi(&directory.state["agents"][first]) && crate::direct_delivery::pi_pane::observe(&endpoint,
                    std::time::Instant::now() + std::time::Duration::from_secs(3))?.rpc {
                    return Err("--bare is not supported for Pi RPC".into());
                }
            }
            if let Err(error) = crate::coordinator::retire_legacy_coordinator(&directory.workspace)
            {
                eprintln!("Warning: {error}; delivering anyway.");
            }
            Ok(())
        });
    }
    // Execution faults belong to their recipient. Already-admitted siblings run
    // independently, with the existing durability and native submission receipts.
    let mut results = Vec::new();
    for (key, directory, recipients, signature, offline) in &admitted {
        for recipient in recipients {
            let outcome = bare_checks[key]
                .clone()
                .and_then(|()| send_one(&req, *signature, directory, recipient, framing, *offline, &mut options));
            match outcome {
                Ok(receipt) => results.push(json!(ReceiptWire(&receipt, &req))),
                Err(error) if batch => results.push(json!({"recipient":recipient,"ok":false,"error":error})),
                Err(error) => return Err(error),
            }
        }
    }
    if !batch {
        return Ok(results.remove(0));
    }
    let sent = results
        .iter()
        .filter(|r| r["delivery"] == "physical" || r["disposition"].is_string() && r["live"] == true)
        .count();
    let stored = results.iter().filter(|r| r["stored"] == true).count();
    let failed = results
        .iter()
        .any(|r| r["ok"] == false || r.get("delivery_error").is_some());
    Ok(
        json!({"ok":results.iter().any(|r| r["ok"] == true),"status":if failed {"partial"} else if sent > 0 {"sent"} else {"stored"},
        "sent":sent,"stored":stored,"results":results,"messages":results}),
    )
}

fn effective_sink(presentation: &PresentationRequest, report: bool) -> PresentationSink {
    if report {
        crate::messaging::presentation::decide_presentation(presentation,
            crate::messaging::presentation::PresentationSource::ReportResult).effective_sink
    } else {
        presentation.sink
    }
}

fn send_one(
    req: &Request<'_>,
    authority: Authority<'_>,
    directory: &crate::direct_delivery::Directory,
    recipient: &str,
    framing: Framing,
    offline_leader: bool,
    options: &mut Options<'_>,
) -> Result<SendReceipt, String> {
    // Address membership and bare dialect have already passed admission.
    let home = options.cli_home.unwrap_or(req.workspace);
    let (source_sender, mut origin) = message_source(authority, home);
    if options.cli_home.is_some() {
        // A CLI member keeps its home provenance unless it signed as this team's leader.
        if matches!(authority, Authority::Operator { .. }) {
            origin = directory.team.as_ref().map(|team| (directory.workspace.clone(), team.clone()));
        }
    } else if source_sender == "leader" {
        // One terminal can lead several teams, including teams created after MCP launch.
        let caller = crate::tmux_backend::socket_name_from_tmux_env()
            .zip(std::env::var("TMUX_PANE").ok()).or_else(|| {
                let (workspace, team) = origin.as_ref()?;
                let leader = crate::direct_delivery::directory(workspace, Some(team)).ok()?.endpoint("leader").ok()?;
                Some((leader.socket, leader.pane_id))
            });
        if caller.as_ref().is_some_and(|(socket, pane)| {
            directory.endpoint("leader").is_ok_and(|leader|
                crate::direct_delivery::leader_target_is_sender(&leader, Some(socket), Some(pane)))
        }) {
            origin = directory.team.as_ref().map(|team| (directory.workspace.clone(), team.clone()));
        } else if let Some((socket, pane)) = caller {
            let workspace = origin.as_ref().map_or(req.workspace, |(workspace, _)| workspace.as_path());
            if same_workspace(workspace, req.workspace) {
                if let Some(source) = crate::direct_delivery::leader_directory_for_terminal(workspace, &socket, &pane) {
                    origin = source.team.map(|team| (source.workspace, team));
                }
            }
        }
    }
    let origin = origin.map(|(workspace, team)| {
        let workspace = crate::model::paths::canonical_run_workspace(&workspace).unwrap_or(workspace);
        (workspace, team)
    });
    let qualified;
    let sender = match &origin {
        Some((workspace, team)) if same_workspace(workspace, &directory.workspace)
            && directory.team.as_deref() == Some(team.as_str()) => source_sender.as_str(),
        Some((workspace, team)) => {
            qualified = format!("{}::{team}/{source_sender}", workspace.display());
            &qualified
        }
        None => authority.sender(),
    };
    let kind = if req.envelope.is_some() {
        "result"
    } else {
        "message"
    };
    let mut record = crate::inbox_store::record(
        sender,
        recipient,
        req.content,
        directory.team.as_deref(),
        kind,
    );
    if let Some((workspace, team)) = &origin {
        record["origin_workspace"] = json!(workspace);
        record["origin_team"] = json!(team);
    }
    if framing == Framing::Bare { record["framing"] = json!("bare"); }
    record["presentation"] = serde_json::to_value(req.presentation).map_err(|e| e.to_string())?;
    record["provenance"] = json!({"authority":match authority { Authority::Operator {..} => "operator", Authority::Seat {..} => "seat" },"sender":sender,"team":directory.team});
    if let Some(task) = req.task_id {
        record["task_id"] = json!(task);
    }
    if let Some(statuses) = options.report_status {
        record["report_status"] = json!(statuses);
    }
    if let Some(id) = req.message_id {
        if id.starts_with("ss1:") {
            record["dedupe_key"] = json!(id);
        } else {
            record["message_id"] = json!(id);
            record["request_id"] = json!(id);
        }
    }
    let mut report = options.report.take();
    if let Some(envelope) = req.envelope {
        record["envelope"] = envelope.clone();
        if report.is_some() {
            record["task_id"] = envelope["task_id"].clone();
        }
        // Scope, caller and normalized business payload define a report retry. No
        // generated timestamp or process id can turn a retry into another report.
        let mut payload = envelope.clone();
        if let Some(fields) = payload.as_object_mut() {
            if let Some(token) = fields.remove("dedupe_key") {
                if !token.is_string() {
                    return Err("invalid_dedupe_key".into());
                }
                record["dedupe_key"] = token;
            }
            fields.remove("record_ref");
        }
        let mut identity = json!([
            directory.workspace,
            directory.team,
            sender,
            recipient,
            payload
        ]);
        // Only a bound result has a round. A new round must not match the
        // closing report of a previous one, even if all business fields match.
        if let Some(round) = report.as_ref().and_then(|report| report.round.as_ref()) {
            identity.as_array_mut().unwrap().push(json!(round));
        }
        identity.sort_all_objects();
        record["request_id"] = json!(format!(
            "result-{:x}",
            Sha256::digest(serde_json::to_vec(&identity).map_err(|e| e.to_string())?)
        ));
    }
    let sink = effective_sink(req.presentation, req.envelope.is_some());
    #[cfg(unix)]
    let rpc = directory.requires_structured(recipient);
    #[cfg(unix)]
    if rpc && (req.envelope.is_some() || !req.mailbox) && sink == PresentationSink::Leader {
        if let Some(provenance) = crate::structured::provenance(directory, recipient) {
            record["provenance"]["pi_rpc"] = provenance;
        }
    }
    // An absent sidecar is retryable only for frames written by this protocol.
    record["submission_tracking"] = json!(1);
    let bound = report.as_ref().is_some_and(|r| r.round.is_some() || r.duplicate.is_some());
    let mut retry = report.as_mut().and_then(|r| r.duplicate.take());
    if bound {
        // Validate explicit references too, but never let a prior round's
        // otherwise identical result consume a newly opened task.
        if let Some(token) = record["dedupe_key"].as_str() {
            let root = crate::inbox_store::root(&directory.workspace, recipient, directory.team.as_deref())?;
            let explicit = crate::inbox_store::referenced_request(&root, token, &record)?;
            if explicit.record["request_id"] == record["request_id"] {
                retry = Some(explicit);
            }
            record.as_object_mut().unwrap().remove("dedupe_key");
        }
    }
    let stored = if let Some(duplicate) = retry {
        duplicate
    } else if options.followup_notice {
        // A recovered failure notice has a stable ID even outside the ordinary retry window.
        crate::inbox_store::store_with_window(&directory.workspace, recipient, &record, usize::MAX)?
    } else { crate::inbox_store::store(&directory.workspace, recipient, &record)? };
    let id = stored.record["message_id"]
        .as_str()
        .ok_or("stored record has no message id")?;
    let mut result = SendReceipt::stored(recipient, id, &stored.reference, stored.duplicate, framing == Framing::Bare);
    if let Some(report) = report {
        if let Err(error) = report.close(&stored) {
            result.note(Diagnostic::ObservationWarning(format!("task closure failed: {error}")));
        }
    }
    let observe_native_history = |id: &str, result_at: bool| {
        let row = &directory.state["agents"][id];
        #[cfg(unix)]
        let rpc_sender = result_at && row["pi_rpc"].is_object();
        #[cfg(not(unix))]
        let rpc_sender = false;
        if !row["contract_instance"].is_string() && !rpc_sender { return Ok(()); }
        let team = directory.team.as_deref().ok_or("missing native history owner")?;
        crate::provider::session::capture::record_native_history(
            &directory.workspace, team, id, row, result_at,
        )
    };
    if req.envelope.is_some() && !stored.duplicate {
        if let Authority::Seat { team, .. } = authority {
            if directory.team.as_deref() == Some(team) && same_workspace(home, &directory.workspace) {
                if let Err(error) = observe_native_history(&sender_in_directory(authority, directory), true) {
                    result.note(Diagnostic::ObservationWarning(error));
                }
            }
        }
    }
    if (recipient == "leader" && crate::state::node_owner::is_node(&directory.state["leader_receiver"]))
        || (req.envelope.is_none() && req.mailbox) || sink != PresentationSink::Leader {
        return Ok(result);
    }
    if offline_leader {
        result.submission = Some(SubmissionPhase::NotAttempted);
        result.note(Diagnostic::DeliveryError("recipient_not_running: leader".into()));
        return Ok(result);
    }
    if bound && stored.duplicate {
        // Even a not-attempted or interrupted notification is not replayed.
        let root = crate::inbox_store::root(&directory.workspace, recipient, directory.team.as_deref())?;
        let phase = super::seat_store::read_json(&stored.reference.submission_path(&root), 4096)
            .ok().flatten().and_then(|v| v["phase"].as_str().map(str::to_owned));
        result.submission = phase.map(SubmissionPhase::Prior);
        return Ok(result);
    }
    let observe_sender = || {
        let local = match authority {
            Authority::Seat { team, .. } if directory.team.as_deref() == Some(team)
                && same_workspace(home, &directory.workspace) => sender_in_directory(authority, directory),
            _ => String::new(),
        };
        crate::provider::session::capture::observe_physical_delivery(
            &directory.workspace, directory.team.as_deref(), &directory.state, &local, recipient,
        )
    };
    #[cfg(unix)]
    let rpc = rpc || stored.record["provenance"].get("pi_rpc").is_some();
    #[cfg(not(unix))]
    let rpc = false;
    let task = req.task_id.filter(|_| req.envelope.is_none());
    // The relay owns its submission lock. Serialize task-bearing RPC senders
    // on a separate per-message inode, never on the seat's task-set lock.
    let submission = if rpc && task.is_none() { None } else {
        let lock = if rpc {
            Submission::lock_with_extension(&directory.workspace, recipient, directory.team.as_deref(), &stored, "sender.lock")
        } else {
            Submission::lock(&directory.workspace, recipient, directory.team.as_deref(), &stored)
        };
        match lock {
            Ok(submission) => Some(submission),
            Err(error) => {
                result.lock_error = Some(error);
                result.submission = Some(SubmissionPhase::NotAttempted);
                return Ok(result);
            }
        }
    };
    let mut attempt = None;
    if let (Some(task), Some(guard)) = (task, &submission) {
        if guard.phase == "not_attempted" {
            match remember_task(directory, recipient, task, id, req.content, options.report_status) {
                Ok(token) => attempt = Some(token),
                Err(error) => {
                    result.ok = false;
                    result.submission = Some(SubmissionPhase::NotAttempted);
                    result.note(Diagnostic::DeliveryError(format!("task_binding_failed: {error}")));
                    return Ok(result);
                }
            }
        } else if rpc {
            result.submission = Some(SubmissionPhase::Prior(guard.phase.clone()));
            return Ok(result);
        }
    }
    let finish = |mut result: SendReceipt| {
        if result.submission.as_ref().is_some_and(|phase| phase.as_str() == "not_attempted") {
            if let Some(token) = attempt {
                if let Err(error) = super::task_context::withdraw(directory, recipient, &token) {
                    result.note(Diagnostic::ObservationWarning(format!("task withdrawal failed: {error}")));
                }
            }
        }
        Ok(result)
    };
    #[cfg(unix)]
    if rpc {
        rpc_delivery(directory, recipient, &stored, &mut result);
        if result.accepted() {
            if let Err(error) = observe_sender() { result.note(Diagnostic::ObservationWarning(error)); }
        }
        return finish(result);
    }
    let submission = submission.unwrap();
    let (text, body_at) = if framing == Framing::Bare { (req.content.to_owned(), 0) }
        else { render_with_body(&sender_label(sender, origin.as_ref().map(|(ws, team)| (ws.as_path(), team.as_str())), &directory.workspace, directory.team.as_deref()), req.content, id, req.envelope.is_some()) };
    // Presence of leader_receiver alone predates the native protocol. It is
    // not a capability: a running pre-upgrade Pi must still receive via tmux.
    if let Some((receiver, dir)) = pi_native_receiver(directory, recipient) {
        if let Err(error) = pi_leader_delivery(receiver, &dir, &submission, &stored, &text, &mut result) {
            result.note(Diagnostic::DeliveryError(error));
        } else if result.accepted() {
            if let Err(error) = observe_sender() { result.note(Diagnostic::ObservationWarning(error)); }
        }
        return finish(result);
    }
    result.submission = Some(SubmissionPhase::Prior(submission.phase.clone()));
    if submission.phase != "not_attempted" {
        if framing == Framing::Bare {
            result.ok = submission.phase == "physical";
            result.note(Diagnostic::NoRetry);
            if result.ok { result.note(Diagnostic::SessionNotReobserved); }
        }
        return Ok(result);
    }
    // Persist BEFORE invoking the actuator. A sender crash must never authorize
    // automatic replay of a possibly pasted/submitted prompt.
    if let Err(error) = submission.save("uncertain") {
        result.note(Diagnostic::DeliveryError(error));
        return finish(result);
    }
    let mut followup = None;
    let content = text.get(body_at..).unwrap_or("");
    match directory.send_with_framing(recipient, &text, framing, Some((&stored, &source_sender, content, req.task_id)),
        || Ok(()), (!options.followup_notice && !req.mailbox).then_some(&mut followup)).and_then(|delivery| {
        if delivery["route"] == "contract_executor" {
            result.contract_accepted = Some(delivery["accepted"] == true);
        }
        if let Some(error) = delivery["delivery_error"].as_str() { Err(error.to_owned()) } else { Ok(delivery) }
    }) {
        Ok(delivery) => {
            if delivery["route"] == "pi_tmux_rpc" {
                result.delivered(Delivery::Native, req.envelope.is_some());
                result.rpc_route = "pi_tmux_rpc";
                result.rpc_disposition = delivery["disposition"].as_str().map(str::to_owned);
            } else {
                result.delivered(Delivery::Physical, req.envelope.is_some());
            }
            if framing == Framing::Bare {
                result.note(Diagnostic::SessionNotReobserved);
            } else {
                if let Err(error) = observe_native_history(recipient, false) {
                    result.note(Diagnostic::ObservationWarning(error));
                }
                if let Err(error) = observe_sender() {
                    result.note(Diagnostic::ObservationWarning(error));
                }
            }
            if let Some(pane) = delivery["pane_id"].as_str() { result.note(Diagnostic::Pane(pane.into())); }
            if let Some(dialect) = delivery["dialect"].as_str() { result.note(Diagnostic::Dialect(dialect.into())); }
        }
        Err(error) => {
            let uncertain = error.starts_with("uncertain:");
            if ["non_composer:", "composer_surface_observation_failed:"]
                .iter()
                .any(|reason| error.starts_with(reason) || uncertain && error.contains(reason))
            {
                result.ok = false;
            }
            result.submission = Some(if uncertain { SubmissionPhase::Uncertain } else { SubmissionPhase::NotAttempted });
            if uncertain && (framing == Framing::Bare || error.starts_with("uncertain: Pi RPC")) {
                result.note(Diagnostic::NoRetry);
            }
            if let Some(action) = directory.recovery_action(recipient, &error) {
                result.note(Diagnostic::RecoveryAction(action));
            }
            result.note(Diagnostic::DeliveryError(error));
        }
    }
    let phase = result.submission.as_ref().map_or("uncertain", SubmissionPhase::as_str);
    if let Err(error) = submission.save(phase) {
        if framing == Framing::Bare {
            result.ok = false;
            result.submission = Some(SubmissionPhase::Uncertain);
            result.note(Diagnostic::NoRetry);
        }
        result.note(Diagnostic::SubmissionStateError(error));
    } else if let Some(target) = followup {
        let registered = directory.team.as_deref().ok_or("follow-up has no team".to_string())
            .and_then(|team| super::agenda::Store::submits(&directory.workspace, team))
            .and_then(|store| store.schedule_submit(target, &text, id, &stored.reference));
        match registered {
            Ok(()) => result.note(Diagnostic::RescueScheduled),
            Err(error) => result.note(Diagnostic::SubmissionStateError(error)),
        }
    }
    finish(result)
}

/// System notices use ordinary inbox and physical delivery, but never generate
/// a recursive failure notice if the leader itself is unavailable or busy.
pub(super) fn notify_followup(workspace: &Path, team: &str, id: &str, message: &str) -> Result<(), String> {
    let directory = crate::direct_delivery::directory(workspace, Some(team))?;
    let req = Request { workspace, team: Some(team), to: "leader", content: message,
        message_id: Some(id), task_id: None, presentation: &PresentationRequest::default(),
        envelope: None, mailbox: false };
    send_one(&req, Authority::Operator { sender: "scheduler" }, &directory, "leader", Framing::Framed, false,
        &mut Options { followup_notice: true, ..Default::default() })?;
    Ok(())
}

pub(crate) fn project_submission_rescue(path: &Path, record: &mut Value) -> Result<(), String> {
    if let Some(side) = super::seat_store::read_json(path, 4096)? {
        for key in ["rescue", "rescue_detail"] {
            if let Some(value) = side.get(key) { record[key] = value.clone(); }
        }
    }
    Ok(())
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn only_proven_unsubmitted_records_can_retry_across_process_recovery() {
        let root = std::env::temp_dir().join(format!("submission-test-{}", super::super::seat_store::random_instance().unwrap()));
        let mut record = crate::inbox_store::record("source", "worker", "event", Some("team"), "message");
        record["submission_tracking"] = json!(1);
        let stored = crate::inbox_store::store(&root, "worker", &record).unwrap();
        let open = || Submission::lock(&root, "worker", Some("team"), &stored).unwrap();
        assert_eq!(open().phase, "not_attempted");
        open().save("uncertain").unwrap();
        assert_eq!(open().phase, "uncertain");
        open().save("not_attempted").unwrap();
        assert_eq!(open().phase, "not_attempted");
        open().save("physical").unwrap();
        assert_eq!(open().phase, "physical");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_records_without_submission_evidence_are_not_replayed() {
        let root = std::env::temp_dir().join(format!("submission-legacy-{}", super::super::seat_store::random_instance().unwrap()));
        let record = crate::inbox_store::record("source", "worker", "event", Some("team"), "message");
        let stored = crate::inbox_store::store(&root, "worker", &record).unwrap();
        assert_eq!(Submission::lock(&root, "worker", Some("team"), &stored).unwrap().phase, "unknown");
        std::fs::remove_dir_all(root).unwrap();
    }
}

fn pi_native_receiver<'a>(directory: &'a crate::direct_delivery::Directory, recipient: &str) -> Option<(&'a Value, std::path::PathBuf)> {
    if recipient != "leader" { return None; }
    let receiver = directory.state.get("leader_receiver")?;
    if receiver["provider"] != "pi" || receiver["status"] != "attached" { return None; }
    let team = directory.team.as_deref()?;
    let owner = receiver["leader_session_uuid"].as_str().filter(|v| !v.is_empty())?;
    let dir = crate::lifecycle::launch::pi_mcp::pi_seat_paths(&directory.workspace, team, "leader").runtime_root
        .join(format!("native-{:x}", Sha256::digest(owner.as_bytes())));
    let capability = dir.join("capability.json");
    let cap = super::seat_store::read_json(&capability, 4096).ok()??;
    let patch = cap["version"].as_str()?.strip_prefix("1.6.")?;
    let pid = u32::try_from(cap["pid"].as_u64()?).ok().filter(|v| *v > 0 && *v <= i32::MAX as u32)?;
    if patch.is_empty() || !patch.bytes().all(|b| b.is_ascii_digit()) || (patch.len() > 1 && patch.starts_with('0'))
        || cap["protocol"] != 1 || cap["owner"] != owner || cap["epoch"].as_u64()? == 0
        || cap["epoch"] != receiver["owner_epoch"] || cap["pane"].as_str()? != receiver["pane_id"].as_str()?
        || cap["carrierBirth"].as_str()? != receiver["pane_birth_identity"].as_str()? { return None; }
    // A reused PID isn't the Pi that advertised this capability. Require a
    // live process born before registration, under the original pane carrier.
    use crate::lifecycle::carrier;
    let stamped: chrono::DateTime<chrono::Utc> = capability.metadata().ok()?.modified().ok()?.into();
    let pane = carrier::pane_pid(receiver)?;
    if carrier::process_started_at(pid)? > stamped
        || carrier::birth_identity(pane)? != receiver["pane_birth_identity"].as_str()?
        || (pid != pane && !crate::platform::process_table::ProcessTable::parent_tree(pane).ok()?.contains(&pid)) { return None; }
    Some((receiver, dir))
}

// The inbox is authoritative. This private spool is only the handoff to the Pi
// instance which owns the addressed seat. A timeout is not permission to replay.
fn pi_leader_delivery(receiver: &Value, dir: &Path, submission: &Submission,
    stored: &crate::inbox_store::StoredRecord, text: &str, result: &mut SendReceipt) -> Result<(), String> {
    let key = format!("{:020}-{:x}", stored.reference.seq, Sha256::digest(stored.reference.token().as_bytes()));
    let id = &stored.record["message_id"];
    result.submission = Some(SubmissionPhase::Prior(submission.phase.clone()));
    if submission.phase != "not_attempted" && submission.phase != "native_pending" { return Ok(()); }
    if submission.phase == "not_attempted" {
        submission.save("native_pending")?;
        if stored.record["kind"] == "message" && stored.record["task_id"].is_string() {
            result.submission = Some(SubmissionPhase::NativePending);
        }
        super::seat_store::write_json(&dir.join(format!("{key}.ready")), &json!({
            "id":id, "text":text, "epoch":receiver["owner_epoch"], "pane":receiver["pane_id"]
        }), 512 * 1024)?;
    }
    result.submission = Some(SubmissionPhase::NativePending);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let ack = dir.join("accepted").join(&key);
    loop {
        if let Some(proof) = super::seat_store::read_json(&ack, 4096)? {
            if proof["id"] != *id || proof["entry"].as_str().is_none() { return Err("invalid pi receipt".into()); }
            result.delivered(Delivery::Native, stored.record["kind"] == "result");
            return Ok(());
        }
        if dir.join(format!("{key}.uncertain")).try_exists().map_err(|e| e.to_string())? {
            result.submission = Some(SubmissionPhase::Uncertain);
            result.note(Diagnostic::NoRetry);
            return Ok(());
        }
        if std::time::Instant::now() >= deadline { return Ok(()); }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[cfg(unix)]
fn rpc_delivery(
    directory: &crate::direct_delivery::Directory,
    recipient: &str,
    stored: &crate::inbox_store::StoredRecord,
    result: &mut SendReceipt,
) {
    use crate::{inbox_store, structured};
    let id = stored.record["message_id"].as_str().unwrap_or_default();
    let row = structured::row(&directory.state, recipient);
    result.rpc_route = structured::route(row);
    let rid = structured::nonce();
    let reply = rid.as_ref().map_err(Clone::clone).and_then(|rid| {
        if stored.record["provenance"]["pi_rpc"].is_null() {
            return Err(format!("{}: missing generation or recipient not running", result.rpc_route));
        }
        structured::inject(directory, recipient, rid, id, &stored.reference.token())
    });
    // A busy admission can drain before this process reopens the sidecar.
    // Its immediate receipt describes the admission, not the subsequent write.
    if reply.as_ref().is_err_and(|e|e == "busy") {
        result.submission = Some(SubmissionPhase::NotAttempted);
        result.note(Diagnostic::DeliveryError(format!("{}: busy", result.rpc_route)));
        return;
    }
    // The relay is the sole writer. A disconnected caller can still distinguish
    // its own durable ack from an earlier sender's receipt for the same record.
    let evidence = inbox_store::root(&directory.workspace, recipient, directory.team.as_deref())
        .and_then(|root| super::seat_store::read_json(&stored.reference.submission_path(&root), 4096));
    let evidence = match evidence {
        Ok(Some(value)) if value["v"] == 1 => value,
        Ok(None) => json!({"phase":"not_attempted"}),
        _ => Value::Null,
    };
    let phase = evidence["phase"].as_str().unwrap_or("uncertain");
    result.submission = Some(SubmissionPhase::Prior(phase.into()));
    if phase == "accepted" && rid.as_deref().ok() == evidence["rid"].as_str() && rid.is_ok() {
        if let Some(value @ ("started" | "queued")) = evidence["disposition"].as_str() {
            result.delivered(Delivery::Native, stored.record["kind"] == "result");
            result.rpc_disposition = Some(value.into());
            return;
        }
    }
    if phase == "uncertain" {
        result.note(Diagnostic::NoRetry);
        let detail = evidence["error"].as_str().filter(|_| evidence["rid"].as_str() == rid.as_deref().ok())
            .map(structured::failure_reason).unwrap_or_else(|| "confirmation unavailable".into());
        result.note(Diagnostic::DeliveryError(format!("uncertain: {} {detail}; do not replay", result.rpc_route)));
    } else if phase == "not_attempted" {
        let error = reply
            .err()
            .map(|error| structured::route_error(result.rpc_route, error))
            .unwrap_or_else(|| format!("{}: not attempted", result.rpc_route));
        result.note(Diagnostic::DeliveryError(error));
    }
}

#[cfg(unix)]
pub(crate) struct RpcSubmission {
    pub text: String,
    submission: Submission,
    root: std::path::PathBuf,
    reference: crate::inbox_store::RecordRef,
}

#[cfg(unix)]
impl RpcSubmission {
    pub fn begin(&self, rid: &str) -> Result<(), String> {
        crate::inbox_store::referenced(&self.root, &self.reference)?;
        self.save(rid, "uncertain", None)
    }
    pub fn failed(&self, rid: &str, reason: &str) -> Result<(), String> {
        super::seat_store::write_json(&self.submission.path,
            &json!({"v":1,"phase":"uncertain","rid":rid,"error":reason}), 4096)
    }
    pub fn reject(&self) -> Result<(), String> {
        self.submission.save("not_attempted")
    }
    pub fn accept(&self, rid: &str, disposition: &str) -> Result<(), String> {
        self.save(rid, "accepted", Some(disposition))
    }
    fn save(&self, rid: &str, phase: &str, disposition: Option<&str>) -> Result<(), String> {
        super::seat_store::write_json(&self.submission.path,
            &json!({"v":1, "phase":phase, "rid":rid, "disposition":disposition}), 4096)
    }
}

/// Reconstruct the one allowed display copy from this team's checksummed log.
/// The socket carries no caller-selected command, prompt, sender, or file path.
#[cfg(unix)]
pub(crate) fn rpc_submission(
    directory: &crate::direct_delivery::Directory,
    agent: &str,
    id: &str,
    token: &str,
    provenance: &Value,
) -> Result<Option<RpcSubmission>, String> {
    use crate::inbox_store::{self, RecordRef, StoredRecord};
    let team = directory.team.as_deref();
    let root = inbox_store::root(&directory.workspace, agent, team)?;
    let reference = RecordRef::parse(token)?;
    let record = inbox_store::referenced(&root, &reference)?;
    let presentation: PresentationRequest = serde_json::from_value(record["presentation"].clone())
        .map_err(|_| "pi_rpc: invalid presentation")?;
    if effective_sink(&presentation, record["kind"] == "result") != PresentationSink::Leader
        || record["provenance"]["team"] != record["team"]
        || !matches!(record["provenance"]["authority"].as_str(), Some("seat" | "operator"))
        || record["v"] != 1 || record["submission_tracking"] != 1 || record["message_id"] != id
        || record["team"].as_str() != team || record["recipient"] != agent || record["framing"] == "bare"
        || record["provenance"]["pi_rpc"] != *provenance || record["provenance"]["sender"] != record["sender"]
        || !matches!(record["kind"].as_str(), Some("message" | "result"))
    {
        return Err("pi_rpc: ineligible inbox record".into());
    }
    let origin = record["origin_workspace"].as_str().zip(record["origin_team"].as_str())
        .map(|(workspace, team)| (Path::new(workspace), team));
    let sender = sender_label(record["sender"].as_str().ok_or("missing sender")?, origin, &directory.workspace, team);
    let text = render(&sender, record["content"].as_str().ok_or("missing content")?, id, record["kind"] == "result");
    let stored = StoredRecord { record, reference, duplicate: false };
    let submission = Submission::lock(&directory.workspace, agent, team, &stored)?;
    if submission.phase != "not_attempted" { return Ok(None); }
    Ok(Some(RpcSubmission { text, submission, root, reference: stored.reference }))
}

struct Submission {
    _lock: std::fs::File,
    path: std::path::PathBuf,
    phase: String,
}
impl Submission {
    fn lock(workspace: &Path, recipient: &str, team: Option<&str>, stored: &crate::inbox_store::StoredRecord) -> Result<Self, String> {
        Self::lock_with_extension(workspace, recipient, team, stored, "lock")
    }
    fn lock_with_extension(workspace: &Path, recipient: &str, team: Option<&str>,
        stored: &crate::inbox_store::StoredRecord, extension: &str) -> Result<Self, String> {
        let path = stored.reference.submission_path(&crate::inbox_store::root(workspace, recipient, team)?);
        super::seat_store::private_dir(path.parent().unwrap())?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let lock = options.open(path.with_extension(extension)).map_err(|e| e.to_string())?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline =>
                    std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(error) => return Err(format!("submission_busy: {error}")),
            }
        }
        let prior = super::seat_store::read_json(&path, 4096)?;
        let phase = match prior {
            Some(value) if value["v"] == 1 => value["phase"].as_str().ok_or("invalid submission phase")?.to_string(),
            Some(_) => return Err("unsupported submission state".into()),
            None if stored.record["submission_tracking"] == 1 => "not_attempted".into(),
            None => "unknown".into(),
        };
        Ok(Self { _lock: lock, path, phase })
    }
    fn save(&self, phase: &str) -> Result<(), String> {
        super::seat_store::write_json(&self.path, &json!({"v":1,"phase":phase}), 4096)
    }
}

fn remember_task(
    directory: &crate::direct_delivery::Directory,
    recipient: &str,
    task: &str,
    message_id: &str,
    content: &str,
    report_status: Option<&[String]>,
) -> Result<String, String> {
    super::task_context::register(directory, recipient, task, message_id, content, report_status)
}

#[cfg(test)]
mod origin_presentation_tests {
    use super::*;

    #[test]
    fn source_labels_are_relative_to_each_recipient() {
        let ws = Path::new("/source/project");
        let origin = Some((ws, "alpha"));
        assert_eq!(sender_label("leader", origin, ws, Some("alpha")), "leader");
        assert_eq!(sender_label("worker", origin, ws, Some("alpha")), "worker");
        assert_eq!(sender_label("leader", origin, ws, Some("beta")), "leader of team alpha");
        assert_eq!(sender_label("/source/project::alpha/leader", origin, ws, Some("alpha")), "leader");
        assert_eq!(sender_label("worker", origin, ws, Some("beta")), "worker of team alpha");
        assert_eq!(sender_label("leader", origin, Path::new("/other"), Some("alpha")),
            "leader of team alpha in project");
        assert_eq!(sender_label("operator", None, ws, Some("alpha")), "operator");
        assert!(render(&sender_label("leader", origin, ws, Some("beta")), "hello", "id", false)
            .starts_with("Team Agent message from leader of team alpha:\n\nhello"));
    }

    #[test]
    fn source_metadata_does_not_use_destination_scope() {
        let (sender, origin) = message_source(
            Authority::Operator { sender: "/source/project::alpha/leader" }, Path::new("/destination"),
        );
        assert_eq!(sender, "leader");
        assert_eq!(origin, Some((Path::new("/source/project").to_path_buf(), "alpha".into())));
        let (sender, origin) = message_source(
            Authority::Seat { sender: "worker", team: "alpha" }, Path::new("/source/project"),
        );
        assert_eq!(sender, "worker");
        assert_eq!(origin, Some((Path::new("/source/project").to_path_buf(), "alpha".into())));
        assert_eq!(message_source(Authority::Operator { sender: "operator" }, Path::new("/destination")),
            ("operator".into(), None));
    }
}
