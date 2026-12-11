//!
//! step 14a · mcp_server::tools — `TeamOrchestratorTools`, the three MCP handlers.

use std::path::{Path, PathBuf};

use serde_json::Value;

// ── REUSE: step 2 model (ids + normalized-envelope value enums) ─────────────
use crate::model::enums::ResultStatus;
use crate::model::ids::{AgentId, TaskId, TeamKey};

// ── REUSE: step 4 event_log / step 7 message_store ──────────────────────────
use crate::event_log::EventLog;

// ── REUSE: step 5 state persist / projection ────────────────────────────────
use crate::direct_delivery::snapshot as load_runtime_state;

// ── REUSE: step 11 messaging delegate surface ───────────────────────────────
use crate::messaging::{self, MessageTarget, TrustedSender};

use super::helpers::{
    ensure_object, non_empty_string, object_fields, tool_runtime_error,
};
use super::normalize::{
    normalize_report_envelope, report_result_integrity_warnings,
    validate_test_evidence_schema,
};
use super::types::{
    Scope, SendOutcome, ToolError, ToolErrorReason, ToolOk, ToolResult,
};

// ═══════════════════════════════════════════════════════════════════════════
// TeamOrchestratorTools — the three typed MCP handlers.
// Identity/scope anchored on spawn-time env (TEAM_AGENT_ID / TEAM_AGENT_OWNER_TEAM_ID);
// handlers validate that identity before delegating to the current station APIs.
// ═══════════════════════════════════════════════════════════════════════════

/// `TeamOrchestratorTools` (`tools.py:72-82`). Worker scope and sender identity
/// are captured at construction. Leader sends use native operator addressing
/// within the workspace, including teams created after the server started.
pub struct TeamOrchestratorTools {
    /// Resolved (`workspace.resolve()`) workspace root.
    workspace: PathBuf,
    /// `TEAM_AGENT_ID` — the sender identity anchor (`None` when absent → `"unknown"`).
    agent_id: Option<AgentId>,
    /// `TEAM_AGENT_OWNER_TEAM_ID` — the scope anchor (`None` → legacy single-team).
    owner_team_id: Option<TeamKey>,
    /// Present only in a managed leader's per-launch MCP declaration.
    leader_uuid: Option<String>,
    /// Display identity captured at startup, never a routing or authorization input.
    team_label: Option<String>,
}

impl TeamOrchestratorTools {
    /// `__init__(workspace)` (`tools.py:79-82`): resolve workspace, read identity/scope
    /// from `TEAM_AGENT_ID` / `TEAM_AGENT_OWNER_TEAM_ID` env (`_text` empties → None).
    pub fn new(workspace: &Path) -> Self {
        Self::for_call(workspace).capture_label()
    }

    pub(super) fn for_call(workspace: &Path) -> Self {
        let agent_id = std::env::var("TEAM_AGENT_ID")
            .ok()
            .and_then(|s| non_empty_string(&s).map(ToString::to_string))
            .map(AgentId::new);
        let owner_team_id = std::env::var("TEAM_AGENT_OWNER_TEAM_ID")
            .ok()
            .and_then(|s| non_empty_string(&s).map(ToString::to_string))
            .map(TeamKey::new);
        let mut tools = Self::bind(workspace, agent_id, owner_team_id);
        if tools.agent_id.as_ref().is_some_and(|id| id.as_str() == "leader") {
            tools.leader_uuid = std::env::var("TEAM_AGENT_MCP_LEADER_UUID").ok().filter(|s| !s.is_empty());
        }
        tools
    }

    /// Test/explicit-injection constructor: bind identity/scope directly instead of
    /// reading env (so contracts can exercise scoped behavior deterministically).
    pub fn with_identity(
        workspace: &Path,
        agent_id: Option<AgentId>,
        owner_team_id: Option<TeamKey>,
    ) -> Self {
        Self::bind(workspace, agent_id, owner_team_id).capture_label()
    }

    fn bind(workspace: &Path, agent_id: Option<AgentId>, owner_team_id: Option<TeamKey>) -> Self {
        Self {
            workspace: std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf()),
            agent_id,
            owner_team_id,
            leader_uuid: None,
            team_label: None,
        }
    }

    /// Validate an identity supplied by an MCP request against the identity captured
    /// when this worker server started. Missing request fields are intentionally valid;
    /// the captured identity is the only fallback. Present values must be non-empty and
    /// equal to that capture, otherwise reject before routing or persistence.
    pub(crate) fn validate_identity_argument(
        &self,
        tool: &str,
        value: Option<&Value>,
    ) -> Result<(), ToolError> {
        let expected = self.require_captured_identity(tool)?;
        let Some(value) = value else {
            return Ok(());
        };
        let Some(provided) = value.as_str().and_then(non_empty_string) else {
            return Err(self.identity_mismatch(tool, expected.as_str(), None));
        };
        if provided != expected.as_str() {
            return Err(self.identity_mismatch(tool, expected.as_str(), Some(provided)));
        }
        Ok(())
    }

    /// Report requests can carry identity in both the top-level argument and the
    /// envelope. Validate both independently so an envelope cannot overwrite the
    /// framework-bound sender after the top-level check.
    pub(crate) fn validate_report_identity_request(
        &self,
        envelope: Option<&Value>,
        explicit_agent_id: Option<&Value>,
    ) -> Result<(), ToolError> {
        self.validate_identity_argument("report_result", explicit_agent_id)?;
        if let Some(value) = envelope
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("agent_id"))
        {
            self.validate_identity_argument("report_result", Some(value))?;
        }
        Ok(())
    }

    fn require_captured_identity(&self, tool: &str) -> Result<&AgentId, ToolError> {
        self.agent_id
            .as_ref()
            .filter(|agent| non_empty_string(agent.as_str()).is_some())
            .ok_or_else(|| self.identity_mismatch(tool, "<missing>", None))
    }

    fn validate_report_identity_text(
        &self,
        envelope: Option<&Value>,
        explicit_agent_id: Option<&str>,
    ) -> Result<(), ToolError> {
        let expected = self.require_captured_identity("report_result")?;
        if let Some(provided) = explicit_agent_id.and_then(non_empty_string) {
            if provided != expected.as_str() {
                return Err(self.identity_mismatch(
                    "report_result",
                    expected.as_str(),
                    Some(provided),
                ));
            }
        } else if explicit_agent_id.is_some() {
            return Err(self.identity_mismatch("report_result", expected.as_str(), None));
        }
        if let Some(value) = envelope
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("agent_id"))
        {
            self.validate_identity_argument("report_result", Some(value))?;
        }
        Ok(())
    }

    fn identity_mismatch(&self, tool: &str, expected: &str, provided: Option<&str>) -> ToolError {
        let mut error = ToolError::new(
            ToolErrorReason::McpScopeRefused,
            format!(
                "identity_mismatch: {tool} agent_id must match framework-injected TEAM_AGENT_ID"
            ),
            "IdentityError",
        );
        error
            .extra
            .insert("status".to_string(), Value::String("refused".to_string()));
        error
            .extra
            .insert("identity_mismatch".to_string(), Value::Bool(true));
        error
            .extra
            .insert("tool".to_string(), Value::String(tool.to_string()));
        error.extra.insert(
            "expected_agent_id".to_string(),
            Value::String(expected.to_string()),
        );
        error.extra.insert(
            "provided_agent_id".to_string(),
            provided.map_or(Value::Null, |value| Value::String(value.to_string())),
        );
        error
    }

    pub(crate) fn validate_send_content(content: &str) -> Result<(), ToolError> {
        if content.trim().is_empty() {
            return Err(ToolError::new(ToolErrorReason::InvalidToolArguments,
                "send_message requires a non-empty string content", "ValueError"));
        }
        Ok(())
    }

    pub fn send_message_with_presentation(
        &self,
        to: &MessageTarget,
        content: &str,
        task_id: Option<&str>,
        requires_ack: Option<bool>,
        scope_override: Option<Scope>,
        mailbox: Option<&Value>,
        presentation: Option<&Value>,
    ) -> Result<SendOutcome, ToolError> {
        self.require_captured_identity("send_message")?;
        let _ = requires_ack;
        if matches!(scope_override, Some(Scope::Workspace)) {
            return Err(self.rpc_scope_refused("send_message", None, Some("workspace")));
        }
        Self::validate_send_content(content)?;
        let normalized = crate::messaging::presentation::normalize_send_presentation(mailbox, presentation)
            .map_err(|error| {
                if matches!(error.as_str(), "mailbox_must_be_boolean" | "mailbox_conflicts_with_deprecated_presentation")
                    || error.starts_with("deprecated_message_class:") {
                    ToolError::new(ToolErrorReason::InvalidToolArguments, error, "ValueError")
                } else { tool_runtime_error(error) }
            })?;
        let sender = self.require_captured_identity("send_message")?.as_str();
        // Keep explicit qualified leader addresses, but resolve bare names in
        // the captured team. An old unbound server still uses legacy addressing.
        let owner_team = if sender == "leader" && self.leader_uuid.is_none() { None } else { self.canonical_owner_team_key()? };
        // Source metadata must not turn the leader's native addressing into a
        // seat scope or prevent sends when its launch team is no longer present.
        let leader_source = self.owner_team_id.as_ref().filter(|_| sender == "leader")
            .and_then(|owner| crate::direct_delivery::directory(&self.workspace, Some(owner.as_str())).ok())
            .and_then(|directory| directory.endpoint("leader").ok().and(directory.team))
            .map(|team| TrustedSender::from_runtime_identity_with_source(
                AgentId::new(sender), self.workspace.display(), &team,
            ));
        let authority = if sender == "leader" {
            crate::station::send::Authority::Operator {
                sender: leader_source.as_ref().map_or(sender, TrustedSender::display_name),
            }
        } else {
            let team = owner_team.as_ref().ok_or_else(|| tool_runtime_error("captured team is unavailable"))?.as_str();
            crate::station::send::Authority::Seat { sender, team }
        };
        let targets = match to {
            MessageTarget::Single(target) => target.clone(),
            MessageTarget::Fanout(targets) => targets.join(","),
            MessageTarget::Broadcast => "*".to_string(),
        };
        let mut value = crate::station::send::execute(crate::station::send::Request {
            workspace: &self.workspace, team: owner_team.as_ref().map(TeamKey::as_str), to: &targets, content,
            task_id, message_id: None, presentation: &normalized.request,
            mailbox: normalized.request.sink != crate::messaging::presentation::PresentationSink::Leader,
            envelope: None,
        }, authority).map_err(tool_runtime_error)?;
        if let Some(warning) = normalized.deprecation { value["warning"] = Value::String(warning); }
        Ok(SendOutcome::Direct(Self::station_result(value)?))
    }

    pub(crate) fn validate_rpc_scope_args(
        &self,
        tool: &str,
        args: &Value,
    ) -> Result<(), ToolError> {
        if let Some(nested) = args.get("task").or_else(|| args.get("envelope")) {
            self.validate_rpc_scope_args(tool, nested)?;
        }
        let requested_team = requested_team_arg(args);
        let requested_scope = requested_scope_arg(args);
        let workspace_override = args.get("workspace").is_some();
        let scope_widens = requested_scope
            .as_deref()
            .is_some_and(|scope| !scope.eq_ignore_ascii_case("team"));
        // The handler resolves its captured scope before performing any work.
        // With no request overrides there is nothing additional to compare.
        if requested_team.is_none() && !workspace_override && !scope_widens {
            return Ok(());
        }
        let owner_team = if tool == "send_message" && self.agent_id.as_ref().is_some_and(|id| id.as_str() == "leader") {
            None
        } else {
            self.canonical_owner_team_key()?
        };
        let team_widens = match (owner_team.as_ref(), requested_team.as_deref()) {
            (_, None) => false,
            (Some(owner), Some(requested)) => {
                // swallow batch 4 C6: an unreadable state cannot verify the requested
                // team — fail closed (structured transient refusal), never compare
                // against an empty substitute.
                let state = match load_runtime_state(&self.workspace) {
                    Ok(state) => state,
                    Err(error) => return Err(self.scope_unverifiable(&error.to_string())),
                };
                let requested_canonical =
                    crate::state::projection::resolve_owner_team_id(&state, requested)
                        .canonical_key()
                        .unwrap_or(requested)
                        .to_string();
                requested_canonical != owner.as_str()
            }
            (None, Some(_)) => true,
        };
        if workspace_override || scope_widens || team_widens {
            return Err(self.rpc_scope_refused(
                tool,
                requested_team.as_deref(),
                requested_scope
                    .as_deref()
                    .or_else(|| workspace_override.then_some("workspace")),
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn report_result_with_presentation(
        &self,
        envelope: Option<&Value>,
        summary: Option<&str>,
        status: Option<&str>,
        changes: Option<&[Value]>,
        tests: Option<&[Value]>,
        risks: Option<&[Value]>,
        artifacts: Option<&[Value]>,
        next_actions: Option<&[Value]>,
        task_id: Option<&str>,
        agent_id: Option<&str>,
        presentation: Option<&Value>,
    ) -> ToolResult {
        // Validate before scope reads, envelope normalization, or result persistence.
        self.validate_report_identity_text(envelope, agent_id)?;
        if let Some(envelope) = envelope {
            self.validate_rpc_scope_args("report_result", envelope)?;
        }
        let owner_team = self.canonical_owner_team_key()?;
        let team = owner_team.as_ref().ok_or_else(|| tool_runtime_error("captured team is unavailable"))?.as_str();
        let sender = self.require_captured_identity("report_result")?.as_str();
        let submitted_task = crate::station::send::submitted_task(&self.workspace, team, sender);
        let task_id = task_id.filter(|task| !task.is_empty()).or(submitted_task.as_deref());
        let mut base = envelope
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        ensure_object(&mut base);
        if let Some(obj) = base.as_object_mut() {
            if !obj.contains_key("presentation") {
                if let Some(presentation) = presentation {
                    obj.insert("presentation".to_string(), presentation.clone());
                }
            }
            if !obj.contains_key("summary") {
                obj.insert(
                    "summary".to_string(),
                    Value::String(
                        summary.map_or_else(|| "completed".to_string(), ToString::to_string),
                    ),
                );
            }
            if !obj.contains_key("status") {
                obj.insert(
                    "status".to_string(),
                    Value::String(status.unwrap_or("success").to_string()),
                );
            }
            if !obj.contains_key("task_id") {
                obj.insert("task_id".to_string(), Value::String(task_id.unwrap_or("manual").to_string()));
            }
            // The framework capture is authoritative even when a matching request
            // value was supplied; this also canonicalizes surrounding whitespace.
            let resolved = self
                .agent_id
                .as_ref()
                .map(|env_agent| env_agent.as_str().to_string())
                .unwrap_or_else(|| "unknown".to_string());
            obj.insert("agent_id".to_string(), Value::String(resolved));
            if !obj.contains_key("changes") {
                obj.insert(
                    "changes".to_string(),
                    Value::Array(changes.unwrap_or(&[]).to_vec()),
                );
            }
            if !obj.contains_key("tests") {
                obj.insert(
                    "tests".to_string(),
                    Value::Array(tests.unwrap_or(&[]).to_vec()),
                );
            }
            if !obj.contains_key("risks") {
                obj.insert(
                    "risks".to_string(),
                    Value::Array(risks.unwrap_or(&[]).to_vec()),
                );
            }
            if !obj.contains_key("artifacts") {
                obj.insert(
                    "artifacts".to_string(),
                    Value::Array(artifacts.unwrap_or(&[]).to_vec()),
                );
            }
            if !obj.contains_key("next_actions") {
                obj.insert(
                    "next_actions".to_string(),
                    Value::Array(next_actions.unwrap_or(&[]).to_vec()),
                );
            }
        }
        if let Err(error) = validate_test_evidence_schema(base.get("tests")) {
            return Err(ToolError::new(
                ToolErrorReason::InvalidToolArguments,
                error,
                "UnsupportedTestEvidenceSchema",
            ));
        }
        let normalized = normalize_report_envelope(&base);
        if let Some(error) = normalized.presentation_error.as_deref() {
            return Err(ToolError::new(
                ToolErrorReason::InvalidToolArguments,
                format!("invalid presentation: {error}"),
                "PresentationError",
            ));
        }
        let warnings = report_result_integrity_warnings(&base, &normalized);
        let mut env_value = base;
        if let Some(obj) = env_value.as_object_mut() {
            obj.entry("schema_version")
                .or_insert_with(|| Value::String("result_envelope_v1".to_string()));
            obj.insert(
                "presentation".to_string(),
                serde_json::to_value(&normalized.presentation).unwrap_or(Value::Null),
            );
        }
        if !warnings.is_empty() {
            if let Some(obj) = env_value.as_object_mut() {
                obj.insert("warnings".to_string(), Value::Array(warnings));
            }
        }
        let summary = env_value.get("summary").and_then(Value::as_str).unwrap_or("");
        let presentation = crate::messaging::presentation::PresentationRequest {
            sink: normalized.presentation.sink, class: normalized.presentation.class,
            case_id: normalized.presentation.case_id.clone(),
        };
        let value = crate::station::send::execute(crate::station::send::Request {
            workspace: &self.workspace, team: Some(team), to: "leader", content: summary,
            task_id: env_value["task_id"].as_str(), message_id: None,
            presentation: &presentation,
            mailbox: normalized.presentation.sink != crate::messaging::presentation::PresentationSink::Leader,
            envelope: Some(&env_value),
        }, crate::station::send::Authority::Seat { sender, team }).map_err(tool_runtime_error)?;
        Self::station_result(value)
    }

    fn station_result(value: Value) -> ToolResult {
        if value["status"] == "refused" {
            let reason = serde_json::from_value(value["error_code"].clone())
                .unwrap_or(ToolErrorReason::InternalRuntimeError);
            let mut error = ToolError::new(reason,
                value["message"].as_str().unwrap_or("request refused"), format!("{reason:?}"));
            error.extra = object_fields(value);
            Err(error)
        } else {
            Ok(ToolOk { fields: object_fields(value) })
        }
    }

    /// `get_team_status`: return the owner-team-scoped machine-readable status.
    pub fn get_team_status(&self) -> ToolResult {
        let owner_team = self.canonical_owner_team_key()?;
        let mut status = super::lifecycle_tools::get_team_status(&self.workspace, owner_team.as_ref())?;
        let selected = crate::state::selector::resolve_active_team_readonly(&self.workspace,
            owner_team.as_ref().map(TeamKey::as_str), crate::state::selector::SelectorMode::RuntimeOnly).map_err(tool_runtime_error)?;
        status.fields.insert("sibling_warning".into(), crate::state::roster_siblings::sibling_warning(&selected.run_workspace, &selected.state, &selected.team_key));
        status.fields.insert("team_key".into(), Value::String(selected.team_key));
        Ok(status)
    }

    fn capture_label(mut self) -> Self {
        if let Some(owner) = &self.owner_team_id {
            self.team_label = read_team_label(&self.workspace, owner.as_str())
                // A managed leader knows its allocated team even before registration.
                .or_else(|| self.leader_uuid.as_ref().map(|_| owner.as_str().to_owned()));
        }
        self
    }

    pub(crate) fn captured_team(&self) -> Option<&str> { self.team_label.as_deref() }

    fn canonical_owner_team_key(&self) -> Result<Option<TeamKey>, ToolError> {
        // Single worker MCP owner resolver: TEAM_AGENT_OWNER_TEAM_ID must resolve
        // through state::projection::resolve_owner_team_id to the runtime team key.
        // Unresolved/ambiguous owner scope emits mcp.scope_refused; never fallback
        // to active/top-level/sibling teams in a multi-team state.
        if let Some(expected) = &self.leader_uuid {
            let owner = self.owner_team_id.as_ref().ok_or_else(|| self.scope_refused("managed leader team missing"))?;
            let state = crate::direct_delivery::snapshot(&self.workspace).map_err(|e| self.scope_unverifiable(&e))?;
            let receiver = &state["teams"][owner.as_str()]["leader_receiver"];
            if receiver["leader_session_uuid"].as_str() != Some(expected.as_str()) || receiver["status"] != "attached" {
                return Err(self.scope_refused("managed leader binding changed"));
            }
            return Ok(Some(owner.clone()));
        }
        let state = crate::direct_delivery::owner_scope_snapshot(&self.workspace,
            self.owner_team_id.as_ref().map(TeamKey::as_str))
            .map_err(|error| self.scope_unverifiable(&error))?;
        let Some(owner_team_id) = &self.owner_team_id else {
            // swallow batch 4 C5-C8 (MUST-16 fail-closed): the runtime state is the
            // scope truth source — when it cannot be read, the gate REFUSES with a
            // structured transient scope_unverifiable instead of silently treating
            // the workspace as legacy single-team (silent privilege widening).
            if state
                .get("teams")
                .and_then(Value::as_object)
                .is_some_and(|teams| !teams.is_empty())
            {
                return Err(
                    self.scope_refused("TEAM_AGENT_OWNER_TEAM_ID is required for multi-team MCP")
                );
            }
            return Ok(None);
        };
        match canonicalize_owner_team_id(&state, owner_team_id.as_str()) {
            Some(team) => Ok(Some(TeamKey::new(team))),
            None => Err(self.scope_refused("owner team could not be resolved")),
        }
    }

    /// swallow batch 4 C5/C6/N38: the structured FAIL-CLOSED refusal for "the scope
    /// could not be verified" (state read failed). Transient by design — the same call
    /// passes once the state is readable again; the caller's self-reported scope is
    /// never trusted as a fallback (MUST-16 ceiling).
    fn scope_unverifiable(&self, io_error: &str) -> ToolError {
        let _ = EventLog::new(&self.workspace).write(
            "mcp.scope_state_read_failed",
            serde_json::json!({
                "reason": "scope_unverifiable",
                "requested_owner_team_id": self.owner_team_id.as_ref().map(TeamKey::as_str),
                "error": io_error,
            }),
        );
        let mut extra = serde_json::Map::new();
        extra.insert("status".to_string(), Value::String("refused".to_string()));
        extra.insert(
            "kind".to_string(),
            Value::String("scope_unverifiable".to_string()),
        );
        extra.insert(
            "next_action".to_string(),
            Value::String("retry shortly or check the runtime state path".to_string()),
        );
        ToolError {
            reason: ToolErrorReason::McpScopeRefused,
            exc_type: "McpScopeUnverifiable".to_string(),
            message: format!("scope_unverifiable: state read failed: {io_error}"),
            extra,
        }
    }

    fn scope_refused(&self, message: &str) -> ToolError {
        let canonical_owner_team_id = self.canonical_owner_team_key_for_event();
        let _ = EventLog::new(&self.workspace).write(
            "mcp.scope_refused",
            serde_json::json!({
                "reason": "scope_refused",
                "requested_owner_team_id": self.owner_team_id.as_ref().map(TeamKey::as_str),
                "owner_team_id": canonical_owner_team_id,
                "canonical_owner_team_id": canonical_owner_team_id,
                "message": message,
            }),
        );
        let mut extra = serde_json::Map::new();
        extra.insert("status".to_string(), Value::String("refused".to_string()));
        extra.insert("hint".to_string(), Value::String(message.to_string()));
        ToolError {
            reason: ToolErrorReason::McpScopeRefused,
            exc_type: "McpScopeRefused".to_string(),
            message: "mcp.scope_refused".to_string(),
            extra,
        }
    }

    fn rpc_scope_refused(
        &self,
        tool: &str,
        requested_team: Option<&str>,
        requested_scope: Option<&str>,
    ) -> ToolError {
        let owner_team_id = self.canonical_owner_team_key_for_event();
        let agent_id = self
            .agent_id
            .as_ref()
            .map(AgentId::as_str)
            .unwrap_or("unknown");
        let _ = EventLog::new(&self.workspace).write(
            "mcp.scope_refused",
            serde_json::json!({
                "reason": "rpc_scope_override",
                "tool": tool,
                "agent_id": agent_id,
                "owner_team_id": owner_team_id,
                "requested_team": requested_team,
                "requested_scope": requested_scope,
            }),
        );
        let mut extra = serde_json::Map::new();
        extra.insert("status".to_string(), Value::String("refused".to_string()));
        extra.insert("tool".to_string(), Value::String(tool.to_string()));
        extra.insert("agent_id".to_string(), Value::String(agent_id.to_string()));
        extra.insert(
            "owner_team_id".to_string(),
            owner_team_id.map_or(Value::Null, Value::String),
        );
        extra.insert(
            "requested_team".to_string(),
            requested_team.map_or(Value::Null, |team| Value::String(team.to_string())),
        );
        extra.insert(
            "requested_scope".to_string(),
            requested_scope.map_or(Value::Null, |scope| Value::String(scope.to_string())),
        );
        ToolError {
            reason: ToolErrorReason::McpScopeRefused,
            exc_type: "McpScopeRefused".to_string(),
            message: "mcp.scope_refused".to_string(),
            extra,
        }
    }

    fn canonical_owner_team_key_for_event(&self) -> Option<String> {
        let owner_team_id = self.owner_team_id.as_ref()?;
        let state = load_runtime_state(&self.workspace).ok()?;
        canonicalize_owner_team_id(&state, owner_team_id.as_str())
    }
}

fn canonicalize_owner_team_id(state: &Value, owner_team_id: &str) -> Option<String> {
    crate::state::projection::resolve_owner_team_id(state, owner_team_id)
        .canonical_key()
        .map(ToString::to_string)
}

// Read only the owner's naming fields. Unknown values (including agent rosters
// and history) are skipped by the reader without buffering their JSON bytes.
fn read_team_label(workspace: &Path, owner: &str) -> Option<String> {
    use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
    use serde::Deserializer;
    use std::fmt;

    // Walk the owner alias paths one scalar at a time; even a long list of
    // historical names is not retained. Values of the wrong shape are ignored.
    #[derive(Clone, Copy)]
    enum Field { Row, Team, List, Text }
    struct Alias<'a>(Field, &'a str);
    impl<'de> DeserializeSeed<'de> for Alias<'_> {
        type Value = bool;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> { d.deserialize_any(self) }
    }
    impl<'de> Visitor<'de> for Alias<'_> {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("an owner alias") }
        fn visit_str<E>(self, name: &str) -> Result<bool, E> { Ok(matches!(self.0, Field::Text) && name == self.1) }
        fn visit_unit<E>(self) -> Result<bool, E> { Ok(false) }
        fn visit_bool<E>(self, _: bool) -> Result<bool, E> { Ok(false) }
        fn visit_u64<E>(self, _: u64) -> Result<bool, E> { Ok(false) }
        fn visit_i64<E>(self, _: i64) -> Result<bool, E> { Ok(false) }
        fn visit_f64<E>(self, _: f64) -> Result<bool, E> { Ok(false) }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
            if matches!(self.0, Field::List) {
                while let Some(found) = seq.next_element_seed(Alias(Field::Text, self.1))? {
                    if found {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        return Ok(true);
                    }
                }
            } else { while seq.next_element::<IgnoredAny>()?.is_some() {} }
            Ok(false)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut row: A) -> Result<bool, A::Error> {
            let mut found = false;
            while let Some(key) = row.next_key::<String>()? {
                let field = match (self.0, key.as_str()) {
                    (Field::Row, "team") => Some(Field::Team),
                    (Field::Team, "name" | "id") | (Field::Row, "name" | "team_name" | "team_id" | "spec_name"
                        | "legacy_owner_team_id" | "legacy_team_id" | "legacy_team_name" | "legacy_alias") => Some(Field::Text),
                    (Field::Row, "legacy_aliases" | "legacy_team_aliases" | "legacy_owner_team_ids" | "aliases") => Some(Field::List),
                    _ => None,
                };
                if let Some(field) = field.filter(|_| !found) { found = row.next_value_seed(Alias(field, self.1))?; }
                else { row.next_value::<IgnoredAny>()?; }
            }
            Ok(found)
        }
    }

    struct Teams<'a>(&'a str);
    impl<'de> DeserializeSeed<'de> for Teams<'_> {
        type Value = Option<Option<String>>; // no team rows vs. an unresolved owner
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> { d.deserialize_any(self) }
    }
    impl<'de> Visitor<'de> for Teams<'_> {
        type Value = Option<Option<String>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("team names") }
        fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_map<A: MapAccess<'de>>(self, mut teams: A) -> Result<Self::Value, A::Error> {
            let (mut any, mut exact, mut ambiguous, mut alias) = (false, false, false, None);
            while let Some(key) = teams.next_key::<String>()? {
                any = true;
                exact |= key == self.0;
                if exact || ambiguous {
                    teams.next_value::<IgnoredAny>()?;
                } else if teams.next_value_seed(Alias(Field::Row, self.0))? {
                    ambiguous = alias.replace(key).is_some();
                }
            }
            Ok(any.then(|| if exact { Some(self.0.to_owned()) } else if ambiguous { None } else { alias }))
        }
    }

    struct Root<'a>(&'a str);
    impl<'de> Visitor<'de> for Root<'_> {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("runtime team identity") }
        fn visit_map<A: MapAccess<'de>>(self, mut root: A) -> Result<Self::Value, A::Error> {
            let mut legacy = serde_json::Map::new();
            let mut teams = None;
            while let Some(key) = root.next_key::<String>()? {
                match key.as_str() {
                    "teams" => teams = root.next_value_seed(Teams(self.0))?,
                    "active_team_key" | "team_key" | "team_dir" | "spec_path" | "session_name" => {
                        legacy.insert(key, root.next_value::<Option<String>>()?.into());
                    }
                    _ => { root.next_value::<IgnoredAny>()?; }
                }
            }
            Ok(teams.unwrap_or_else(|| canonicalize_owner_team_id(&Value::Object(legacy), self.0)))
        }
    }

    let owner = non_empty_string(owner)?;
    let path = crate::state::persist::runtime_state_path(workspace);
    let file = std::fs::File::open(&path).or_else(|err| {
        if err.kind() != std::io::ErrorKind::NotFound { return Err(err); }
        std::fs::File::open(path.parent().and_then(Path::parent).ok_or(err)?.join(crate::state::persist::RUNTIME_STATE_FILENAME))
    }).ok()?;
    let mut json = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    let label = json.deserialize_map(Root(owner)).ok()?;
    json.end().ok()?;
    label
}

fn requested_team_arg(args: &Value) -> Option<String> {
    [
        "team",
        "team_id",
        "owner_team_id",
        "owner_team",
        "target_team",
    ]
    .iter()
    .find_map(|key| {
        args.get(*key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    })
    .map(ToString::to_string)
}

fn requested_scope_arg(args: &Value) -> Option<String> {
    args.get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| args.get("workspace").map(|_| "workspace".to_string()))
}
