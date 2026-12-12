use super::{shell_quote, AttachContext, BriefNode, ProbeNode, ProbeResult, RegisteredNode};
use serde_json::Value;
use std::path::Path;

enum MatchResult<'a> {
    Missing,
    Unique(&'a ProbeNode),
    Ambiguous,
}

pub(super) fn project_node_with_attach(
    node: &RegisteredNode,
    probe: Option<&Option<ProbeResult>>,
) -> (BriefNode, Option<AttachContext>) {
    let stopped = matches!(
        node.lifecycle.as_deref(),
        Some("stopped" | "done" | "failed" | "error" | "terminated")
    );
    let matched = match_result(node, probe);
    if stopped {
        let projected = match matched {
            MatchResult::Missing => BriefNode {
                name: node.name.clone(),
                provider: node.provider.clone(),
                model: node.model.clone(),
                effort: node.effort.clone(),
                runtime_status: "stopped".to_string(),
                activity: "unknown".to_string(),
                health: "unknown".to_string(),
                session_name: None,
                tmux_command: None,
                observation_reason: None,
            },
            MatchResult::Unique(_) | MatchResult::Ambiguous => BriefNode::unknown(node).with_reason("stopped_registration_has_live_pane"),
        };
        return (projected, None);
    }
    let MatchResult::Unique(observed) = matched else {
        let reason = if matches!(matched, MatchResult::Ambiguous) {
            "pane_observation_ambiguous"
        } else if node.endpoint.is_none() {
            "endpoint_unregistered"
        } else if node.session.is_none() || node.pane.is_none() {
            "pane_binding_incomplete"
        } else if let Some(sample) = probe.and_then(Option::as_ref) {
            if sample.exited.iter().any(|(session, window, pane)| {
                node.session.as_deref() == Some(session.as_str())
                    && node.window.as_deref().is_none_or(|name| name == window)
                    && node.pane.as_deref() == Some(pane.as_str())
            }) { "pane_process_exited" }
            else if matches!(node.lifecycle.as_deref(), Some("starting" | "launching" | "pending")) { "startup_not_yet_observed" }
            else { "registered_pane_not_observed" }
        } else { "endpoint_probe_unavailable" };
        return (BriefNode::unknown(node).with_reason(reason), None);
    };
    if !node.provider.eq_ignore_ascii_case("unknown")
        && !node.provider.eq_ignore_ascii_case(&observed.provider)
    {
        return (BriefNode::unknown(node).with_reason("provider_observation_mismatch"), None);
    }
    let pi_channel = observed.provider.eq_ignore_ascii_case("pi")
        && observed.evidence_method.as_deref() == Some("pi_activity_channel");
    let native_tmux = observed.evidence_method.as_deref() == Some("native_tmux");
    let activity = if observed.provider.eq_ignore_ascii_case("pi") && !pi_channel && !native_tmux {
        "unknown"
    } else {
        valid_activity(&observed.activity)
    };
    let health = if observed.provider.eq_ignore_ascii_case("pi") && !pi_channel && !native_tmux {
        "unknown"
    } else {
        valid_health(&observed.health)
    };
    let tmux_command = tmux_command(node, observed);
    let attach = tmux_command.as_ref().map(|_| AttachContext {
        endpoint: observed.socket.clone(),
        session: observed.session.clone(),
        window: observed.window.clone(),
        pane: observed.pane.clone(),
    });
    (
        BriefNode {
            name: node.name.clone(),
            provider: if node.provider.eq_ignore_ascii_case("unknown") {
                observed.provider.clone()
            } else {
                node.provider.clone()
            },
            model: node.model.clone(),
            effort: node.effort.clone(),
            runtime_status: "running".to_string(),
            activity: activity.to_string(),
            health: health.to_string(),
            session_name: observed.session_name.clone(),
            tmux_command,
            observation_reason: (activity == "unknown" || health == "unknown").then_some("activity_or_health_not_observed"),
        },
        attach,
    )
}

fn match_result<'a>(
    node: &RegisteredNode,
    probe: Option<&'a Option<ProbeResult>>,
) -> MatchResult<'a> {
    let Some(probe) = probe.and_then(|probe| probe.as_ref()) else {
        return MatchResult::Missing;
    };
    let mut matches = probe
        .nodes
        .iter()
        .filter(|observed| matches_registered(node, observed));
    let Some(first) = matches.next() else {
        return MatchResult::Missing;
    };
    if matches.next().is_some() {
        MatchResult::Ambiguous
    } else {
        MatchResult::Unique(first)
    }
}

fn matches_registered(node: &RegisteredNode, observed: &ProbeNode) -> bool {
    node.endpoint.as_deref() == Some(observed.socket.as_str())
        && node.session.as_deref() == Some(observed.session.as_str())
        // Older registrations may not persist a window. The endpoint,
        // session, and pane tuple remains the narrow compatibility key; a
        // present window is still an exact constraint.
        && node
            .window
            .as_deref()
            .is_none_or(|window| window == observed.window)
        && node.pane.as_deref() == Some(observed.pane.as_str())
}

fn valid_activity(value: &str) -> &str {
    match value {
        "working" | "idle" => value,
        _ => "unknown",
    }
}

fn valid_health(value: &str) -> &str {
    match value {
        "normal" | "abnormal" | "unknown" => value,
        _ => "unknown",
    }
}

fn tmux_command(node: &RegisteredNode, observed: &ProbeNode) -> Option<String> {
    let endpoint = node.endpoint.as_deref()?;
    let target = format!("{}:{}.{}", observed.session, observed.window, observed.pane);
    let flag = if Path::new(endpoint).is_absolute() {
        "-S"
    } else {
        "-L"
    };
    Some(format!(
        "tmux {flag} {} attach -t {}",
        shell_quote(endpoint),
        shell_quote(&target)
    ))
}

pub(super) fn pi_session_activity(rows: &Value, name: &str) -> Option<&'static str> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    let row = rows.get(name)?;
    let id = row["session_id"].as_str().filter(|s| !s.is_empty())?;
    let path = Path::new(row["rollout_path"].as_str()?);
    let cwd = Path::new(row["spawn_cwd"].as_str()?);
    let start = chrono::DateTime::parse_from_rfc3339(row["spawned_at"].as_str()?).ok()?;
    if rows.as_object()?.iter().any(|(other, r)| other != name && r["session_id"].as_str() == Some(id)) { return None; }
    if !std::fs::symlink_metadata(path).ok()?.is_file() { return None; }
    let mut file = BufReader::new(std::fs::File::open(path).ok()?);
    let mut line = String::new();
    (&mut file).take(16384).read_line(&mut line).ok()?;
    if !line.ends_with('\n') { return None; }
    let header: Value = serde_json::from_str(&line).ok()?;
    if header["type"] != "session" || header["id"] != id || Path::new(header["cwd"].as_str()?).canonicalize().ok()? != cwd.canonicalize().ok()? { return None; }
    let offset = file.stream_position().ok()?;
    let end = file.get_ref().metadata().ok()?.len();
    const TAIL: u64 = 128 * 1024;
    if end.saturating_sub(offset) > TAIL {
        file.seek(SeekFrom::Start(end - TAIL)).ok()?;
        line.clear();
        (&mut file).take(TAIL).read_line(&mut line).ok()?;
    }
    let mut tail = String::new();
    file.take(TAIL + 1).read_to_string(&mut tail).ok()?;
    if tail.len() as u64 > TAIL || !tail.ends_with('\n') { return None; }
    for line in tail.lines().rev() {
        let entry: Value = serde_json::from_str(line).ok()?;
        if entry["type"] != "message" { continue; }
        if chrono::DateTime::parse_from_rfc3339(entry["timestamp"].as_str()?).ok()? < start { return None; }
        let msg = &entry["message"];
        return match (msg["role"].as_str()?, msg["stopReason"].as_str()) {
            ("assistant", Some("stop" | "length")) => Some("idle"),
            ("user" | "toolResult", _) | ("assistant", Some("toolUse")) => Some("working"),
            _ => None,
        };
    }
    None
}
