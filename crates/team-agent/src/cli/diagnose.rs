//! Shared status readiness facts.

use serde_json::{json, Value};

pub(crate) fn scoped_readiness(state: &Value, _workspace: &std::path::Path, _team: &str) -> Value {
    #[cfg(unix)]
    if crate::contract_runtime::framework::has_contract(state) {
        use crate::contract_runtime::{backend::Backend, framework::is_contract, pump::status_worker_readiness};
        let mut native = Backend::open_readonly(_workspace, _team).ok();
        return readiness_with(state, |id, agent| {
            if is_contract(agent) {
                native.as_mut().and_then(|backend| status_worker_readiness(backend, id, agent).ok()).unwrap_or_default()
            } else { legacy_worker_readiness(agent) }
        });
    }
    wait_readiness(state)
}

/// Shared status facts, independent of any polling command.
pub(crate) fn wait_readiness(state: &Value) -> Value {
    readiness_with(state, |_, agent| legacy_worker_readiness(agent))
}

fn readiness_with(state: &Value, mut evidence_for: impl FnMut(&str, &Value) -> (bool, bool)) -> Value {
    let agents = state.get("agents").and_then(Value::as_object);
    let mut process_started = false;
    let mut cli_prompt_ready = false;
    let mut mcp_ready = false;
    let mut workers_spawned = false;
    let mut task_prompt_delivered = false;
    let mut awaiting_trust_prompt = false;
    let mut incomplete_sessions = Vec::new();
    // A-5: a missing/unreadable leader_receiver must NOT count as attached —
    // "unreadable is never ready" (doctor/wait-ready truthfulness rule).
    let all_attached_receiver = state
        .get("leader_receiver")
        .and_then(Value::as_object)
        .is_some_and(|receiver| {
            receiver.get("status").and_then(Value::as_str) == Some("attached")
                || receiver
                    .get("pane_id")
                    .and_then(Value::as_str)
                    .is_some_and(|pane| !pane.is_empty() && pane != "__team_agent_unbound__")
        });

    if let Some(agents) = agents {
        process_started = state
            .get("tmux_session_present")
            .map(crate::cli::helpers::python_truthy)
            .map(|present| present || fake_process_started(agents))
            .unwrap_or_else(|| legacy_process_started(agents));
        cli_prompt_ready = !agents.is_empty()
            && agents.values().all(|agent| {
                agent.get("cli_prompt_ready").and_then(Value::as_bool) == Some(true)
                    || agent.get("startup_prompts").and_then(Value::as_str) == Some("complete")
                    || matches!(
                        agent.get("status").and_then(Value::as_str),
                        Some("running" | "busy" | "ready")
                    )
            });
        mcp_ready = !agents.is_empty();
        workers_spawned = !agents.is_empty();
        for (id, agent) in agents {
            let (server_ready, spawned) = evidence_for(id, agent);
            mcp_ready &= server_ready;
            workers_spawned &= spawned;
            if !workers_spawned { break; }
        }
        task_prompt_delivered = !agents.is_empty()
            && (message_counts_positive(state.get("messages"))
                || agents.values().all(|agent| {
                    agent.get("task_prompt_delivered").and_then(Value::as_bool) == Some(true)
                        || agent.get("first_send_at").is_some_and(|v| !v.is_null())
                }));
        awaiting_trust_prompt = agents.values().any(|agent| {
            agent
                .get("startup_prompt_status")
                .or_else(|| agent.get("startup_prompts"))
                .or_else(|| agent.get("status"))
                .and_then(Value::as_str)
                == Some("awaiting_trust_prompt")
        });
        incomplete_sessions =
            crate::session_capture::incomplete_interacted_resumable_agent_ids(state);
    }
    let all_resumable_have_session = incomplete_sessions.is_empty();
    let session_capture_incomplete = !all_resumable_have_session;
    let all_spawned = process_started && cli_prompt_ready && workers_spawned;
    let ready = all_spawned && all_attached_receiver && all_resumable_have_session;
    json!({
        "all_attached_receiver": all_attached_receiver,
        "all_resumable_have_session": all_resumable_have_session,
        "all_spawned": all_spawned,
        "awaiting_trust_prompt": awaiting_trust_prompt,
        "cli_prompt_ready": cli_prompt_ready,
        "incomplete_session_capture_agents": incomplete_sessions.clone(),
        "mcp_ready": mcp_ready,
        "process_started": process_started,
        "ready": ready,
        "session_capture_complete": all_resumable_have_session,
        "session_capture_incomplete": session_capture_incomplete,
        "pending_session_agent_ids": incomplete_sessions,
        "task_prompt_delivered": task_prompt_delivered,
    })
}

fn message_counts_positive(value: Option<&Value>) -> bool {
    let Some(Value::Object(counts)) = value else {
        return false;
    };
    counts.values().any(|count| {
        count
            .as_i64()
            .or_else(|| count.as_u64().and_then(|n| i64::try_from(n).ok()))
            .is_some_and(|n| n > 0)
    })
}

fn legacy_process_started(agents: &serde_json::Map<String, Value>) -> bool {
    !agents.is_empty()
        && agents.values().all(|agent| {
            agent
                .get("pane_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || agent.get("pid").and_then(Value::as_i64).is_some()
                || agent.get("process_started").and_then(Value::as_bool) == Some(true)
                || fake_agent_started(agent)
        })
}

fn fake_process_started(agents: &serde_json::Map<String, Value>) -> bool {
    !agents.is_empty() && agents.values().all(fake_agent_started)
}

fn fake_agent_started(agent: &Value) -> bool {
    agent.get("provider").and_then(Value::as_str) == Some("fake")
        && matches!(
            agent.get("status").and_then(Value::as_str),
            Some("running" | "busy" | "ready")
        )
}

fn legacy_worker_readiness(agent: &Value) -> (bool, bool) {
    let ready = agent
        .get("mcp_config")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| std::path::Path::new(path).exists())
        .unwrap_or_else(|| {
            agent.get("mcp_ready").and_then(Value::as_bool) == Some(true)
                || agent.get("mcp").and_then(Value::as_str) == Some("ready")
        });
    (ready, ready)
}
