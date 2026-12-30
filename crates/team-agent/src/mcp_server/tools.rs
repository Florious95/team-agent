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
use crate::state::caller::{Capture, CaptureFailure};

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
// The server captures the launch once; each call rechecks the same generation.
// ═══════════════════════════════════════════════════════════════════════════

/// `TeamOrchestratorTools` (`tools.py:72-82`). Worker scope and sender identity
/// are captured at construction. Leader sends use native operator addressing
/// within the workspace, including teams created after the server started.
pub struct TeamOrchestratorTools {
    /// Resolved (`workspace.resolve()`) workspace root.
    workspace: PathBuf,
    agent_id: Option<AgentId>,
    owner_team_id: Option<TeamKey>,
    pub(super) binding: Capture,
    /// Display identity captured at startup, never a routing or authorization input.
    team_label: Option<String>,
}

impl TeamOrchestratorTools {
    pub fn new(workspace: &Path) -> Self {
        Self::for_call(workspace)
    }

    pub(super) fn for_call(workspace: &Path) -> Self {
        Self::from_binding(workspace, crate::state::caller::capture(workspace))
    }

    pub(super) fn capture_hint(&self) -> Option<&'static str> {
        Some(match self.binding.as_ref().err()? {
            CaptureFailure::Conflict | CaptureFailure::Unverified(_) => "caller conflicts with a team record or could not be verified; the next call checks again",
            CaptureFailure::Missing => "no team record belongs to this process",
            CaptureFailure::Ambiguous => "more than one team could own this process",
            CaptureFailure::Unreadable => "runtime state could not be read",
        })
    }

    fn call_hint(&self) -> Option<String> {
        Some(match self.binding.as_ref().err()? {
            CaptureFailure::Conflict => "caller conflicts with a team record; the next call checks again".to_owned(),
            CaptureFailure::Unverified(stage) => format!(
                "caller could not be verified ({}); the next call checks again",
                stage.label()
            ),
            _ => self.capture_hint()?.to_owned(),
        })
    }

    pub(super) fn from_binding(workspace: &Path, binding: Capture) -> Self {
        let bound = binding.as_ref().ok();
        let mut tools = Self::bind(
            workspace,
            bound.map(|b| AgentId::new(&b.agent)),
            bound.map(|b| TeamKey::new(&b.team)),
        );
        // A verified launch already supplies the canonical team key.
        tools.team_label = bound.map(|bound| bound.team.clone());
        tools.binding = binding;
        tools
    }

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
            binding: Err(CaptureFailure::Missing),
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

    fn identity_mismatch(&self, tool: &str, expected: &str, provided: Option<&str>) -> ToolError {
        let mut error = ToolError::new(
            ToolErrorReason::McpScopeRefused,
            format!(
                "identity_mismatch: {tool} agent_id must match the verified server identity"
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
        if let Some(hint) = self.call_hint().filter(|_| expected == "<missing>") {
            error.extra.insert("hint".into(), Value::from(hint));
        }
        error
    }

    pub(crate) fn validate_send_content(content: &str) -> Result<(), ToolError> {
        if content.trim().is_empty() {
            return Err(ToolError::new(ToolErrorReason::InvalidToolArguments,
                "send_message requires a non-empty string content", "ValueError"));
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments, reason = "public tool API preserves individually optional request fields")]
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
        let owner_team = if sender == "leader" && self.binding.is_err() {
            None
        } else {
            self.canonical_owner_team_key()?
        };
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
        for nested in [args.get("task"), args.get("envelope")]
            .into_iter()
            .flatten()
        {
            self.validate_rpc_scope_args(tool, nested)?;
        }
        let requested_scope = requested_scope_arg(args);
        let mut teams = [
            "team",
            "team_id",
            "owner_team_id",
            "owner_team",
            "target_team",
        ]
        .into_iter()
        .filter_map(|key| args.get(key))
        .map(|value| value.as_str().unwrap_or_default())
        .peekable();
        if args.get("workspace").is_some()
            || args.get("scope").is_some_and(|scope| {
                !scope
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("team"))
            })
        {
            return Err(self.rpc_scope_refused(tool, teams.next(), requested_scope.as_deref()));
        }
        if teams.peek().is_none() {
            return Ok(());
        }
        if tool == "send_message"
            && self
                .agent_id
                .as_ref()
                .is_some_and(|id| id.as_str() == "leader")
        {
            return Err(self.rpc_scope_refused(tool, teams.next(), requested_scope.as_deref()));
        }
        let owner = self.canonical_owner_team_key()?;
        let state = crate::direct_delivery::snapshot(&self.workspace)
            .map_err(|error| self.scope_unverifiable(&error))?;
        for requested in teams {
            let resolved = crate::state::projection::resolve_owner_team_id(&state, requested);
            if requested.is_empty()
                || owner.as_ref().map(TeamKey::as_str)
                    != Some(resolved.canonical_key().unwrap_or(requested))
            {
                return Err(self.rpc_scope_refused(
                    tool,
                    Some(requested),
                    requested_scope.as_deref(),
                ));
            }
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
        self.validate_report_identity_request(envelope, agent_id.map(Value::from).as_ref())?;
        if let Some(envelope) = envelope {
            self.validate_rpc_scope_args("report_result", envelope)?;
        }
        let mut args = serde_json::json!({
            "envelope": envelope, "status": status, "summary": summary, "task_id": task_id,
            "artifacts": artifacts, "changes": changes, "tests": tests, "risks": risks,
            "next_actions": next_actions,
        });
        if let Some(presentation) = presentation {
            args["presentation"] = presentation.clone();
        }
        self.submit_report(&args)
    }

    pub(super) fn report_result_from_args(&self, args: &Value) -> ToolResult {
        let envelope = args.get("envelope");
        self.validate_report_identity_request(envelope, args.get("agent_id"))?;
        self.validate_rpc_scope_args("report_result", args)?;

        // Keep unrepresentable values intact for the ordered argument errors.
        if ["status", "summary", "task_id"]
            .iter()
            .any(|key| !matches!(args[*key], Value::Null | Value::String(_)))
            || REPORT_LIST_FIELDS
                .iter()
                .any(|key| !matches!(args[*key], Value::Null | Value::Array(_)))
        {
            return self.submit_report(args);
        }
        let list = |key: &str| args[key].as_array().map(Vec::as_slice);
        self.report_result_with_presentation(
            envelope,
            args["summary"].as_str(),
            args["status"].as_str(),
            list("changes"),
            list("tests"),
            list("risks"),
            list("artifacts"),
            list("next_actions"),
            args["task_id"].as_str(),
            args["agent_id"].as_str(),
            args.get("presentation"),
        )
    }

    fn submit_report(&self, args: &Value) -> ToolResult {
        let owner_team = self.canonical_owner_team_key()?;
        let team = owner_team
            .as_ref()
            .ok_or_else(|| tool_runtime_error("captured team is unavailable"))?
            .as_str();
        let sender = self.require_captured_identity("report_result")?.as_str();
        let base = report_envelope(args)?;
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
            let task = obj.entry("task_id").or_insert(Value::Null);
            if task.is_null() || task.as_str().is_some_and(|id| id.trim().is_empty()) {
                *task = args["task_id"].clone();
            }
            obj.insert("agent_id".to_string(), Value::from(sender));
            obj.entry("schema_version")
                .or_insert_with(|| Value::from("result_envelope_v1"));
            // Default only after warnings distinguish missing tests from an explicit [].
            for key in REPORT_LIST_FIELDS {
                obj.entry(key).or_insert_with(|| Value::Array(Vec::new()));
            }
            obj.insert(
                "presentation".to_string(),
                serde_json::to_value(&normalized.presentation).unwrap_or(Value::Null),
            );
            if !warnings.is_empty() {
                obj.insert("warnings".to_string(), Value::Array(warnings));
            }
        }
        use crate::station::task_context::{Report, ReportError};
        let report = Report::select(&self.workspace, team, sender, &mut env_value)
            .map_err(|error| match error {
                ReportError::Invalid(message) => report_argument_error(message),
                ReportError::Runtime(message) => tool_runtime_error(message),
            })?;
        let summary = env_value.get("summary").and_then(Value::as_str).unwrap_or("");
        let presentation = crate::messaging::presentation::PresentationRequest {
            sink: normalized.presentation.sink, class: normalized.presentation.class,
            case_id: normalized.presentation.case_id.clone(),
        };
        let value = crate::station::send::execute_with_framing(crate::station::send::Request {
            workspace: &self.workspace, team: Some(team), to: "leader", content: summary,
            task_id: env_value["task_id"].as_str(), message_id: None,
            presentation: &presentation,
            mailbox: normalized.presentation.sink != crate::messaging::presentation::PresentationSink::Leader,
            envelope: Some(&env_value),
        }, crate::station::send::Authority::Seat { sender, team }, crate::direct_delivery::Framing::Framed,
            crate::station::send::Options { report: Some(report), ..Default::default() }).map_err(tool_runtime_error)?;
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
                .or_else(|| self.binding.is_ok().then(|| owner.as_str().to_owned()));
        }
        self
    }

    pub(crate) fn captured_team(&self) -> Option<&str> { self.team_label.as_deref() }

    fn canonical_owner_team_key(&self) -> Result<Option<TeamKey>, ToolError> {
        if let Ok(expected) = &self.binding {
            let state = crate::direct_delivery::snapshot(&self.workspace).map_err(|e| self.scope_unverifiable(&e))?;
            if expected.agent == "leader" && state["teams"].is_object() && state["teams"].get(&expected.team).is_none() {
                return Err(self.scope_refused("managed leader team missing"));
            }
            if !expected.is_current(&self.workspace, &state) {
                return Err(self.scope_refused(if expected.agent == "leader" {
                    "managed leader binding changed"
                } else {
                    "member binding changed"
                }));
            }
            return Ok(Some(TeamKey::new(&expected.team)));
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
                    self.scope_refused("verified owner team is required for multi-team MCP")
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

const REPORT_LIST_FIELDS: [&str; 5] = ["artifacts", "changes", "tests", "risks", "next_actions"];

fn report_argument_error(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorReason::InvalidToolArguments, message, "ValueError")
}

/// Validate raw arguments before any conversion can turn a wrong type into an omission.
fn report_envelope(args: &Value) -> Result<Value, ToolError> {
    if !matches!(args["envelope"], Value::Null | Value::Object(_)) {
        return Err(report_argument_error(
            "report_result envelope must be an object",
        ));
    }
    let mut base = args["envelope"].clone();
    ensure_object(&mut base);
    let mut invalid = Vec::new();
    let mut conflicts = Vec::new();
    for key in ["status", "summary"] {
        let nested = &base[key];
        let argument = &args[key];
        if [nested, argument]
            .iter()
            .any(|value| !value.is_null() && !value.is_string())
        {
            invalid.push(key);
            continue;
        }
        match (
            nested.as_str().and_then(non_empty_string),
            argument.as_str().and_then(non_empty_string),
        ) {
            (None, None) => invalid.push(key),
            (None, Some(_)) => base[key] = argument.clone(),
            (Some(a), Some(b)) if a != b => conflicts.push(key),
            _ => {}
        }
    }
    if !invalid.is_empty() {
        return Err(report_argument_error(format!(
            "report_result requires non-empty string status and summary; missing or invalid: {}",
            invalid.join(", ")
        )));
    }
    if !conflicts.is_empty() {
        return Err(report_argument_error(format!(
            "report_result got conflicting values in envelope and arguments: {}",
            conflicts.join(", ")
        )));
    }
    let mut invalid_lists = Vec::new();
    for key in REPORT_LIST_FIELDS {
        let value = &args[key];
        if value.is_null() {
            continue;
        }
        if !value.is_array() {
            invalid_lists.push(key);
        } else if base.get(key).is_none() {
            base[key] = value.clone();
        }
    }
    if !invalid_lists.is_empty() {
        return Err(report_argument_error(format!(
            "report_result list arguments must be arrays: {}",
            invalid_lists.join(", ")
        )));
    }
    if base.get("presentation").is_none() {
        if let Some(presentation) = args.get("presentation") {
            base["presentation"] = presentation.clone();
        }
    }
    Ok(base)
}

fn requested_scope_arg(args: &Value) -> Option<String> {
    args.get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| args.get("workspace").map(|_| "workspace".to_string()))
}
