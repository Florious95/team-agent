//!
//! step 14a · mcp_server::wire — stdio loop + JSON-RPC route + tool dispatch + contracts.

use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::Value;

use crate::event_log::EventLog;
use crate::messaging::MessageTarget;
use crate::state::caller::{Binding, Capture, CaptureFailure};

use super::helpers::{json_dumps_default, object_fields};
use super::tools::TeamOrchestratorTools;
use super::types::{
    McpError, McpTool, RpcError, RpcId, RpcMethod, RpcResponse, Scope, SendOutcome,
    ServerRunReport, ToolError, ToolErrorReason, ToolOk, ToolResult,
};

// ═══════════════════════════════════════════════════════════════════════════
// CONTRACTS — TOOLS wire list (contracts.py), derived from McpTool.
// ═══════════════════════════════════════════════════════════════════════════

/// `TOOLS` (`contracts.py:4`): the `tools/list` payload — name/description/inputSchema
/// per tool. **Byte-stable wire single-truth**, derived from [`McpTool`] so name and
/// schema cannot drift from the enum. Returned verbatim by `tools/list`.
pub fn tools_contract() -> Vec<Value> { tools_contract_for(None) }

fn tools_contract_for(team: Option<&str>) -> Vec<Value> {
    let tools = [
        McpTool::SendMessage,
        McpTool::ReportResult,
        McpTool::GetTeamStatus,
    ];
    tools.into_iter().map(|tool| tool_contract(tool, team)).collect()
}

// ═══════════════════════════════════════════════════════════════════════════
// SERVER — stdio loop + JSON-RPC route. THE single external MCP entry surface
// (boundary tests lock handle_mcp / dispatch / TOOLS).
// ═══════════════════════════════════════════════════════════════════════════

/// `dispatch(tools, request)` (`server.py:16-43`): route a `{tool, arguments}` (or
/// `{method, params}`) request to the matching [`TeamOrchestratorTools`] handler.
/// Unknown tool → `Err(ToolError{reason: UnknownTool})`. Argument/runtime errors
/// from the handler propagate as the handler's own [`ToolResult`]; the
/// argument-vs-internal exception split happens in [`handle_mcp`].
pub fn dispatch(tools: &TeamOrchestratorTools, request: &Value) -> ToolResult {
    let tool_value = request
        .get("tool")
        .filter(|v| !v.as_str().is_some_and(str::is_empty))
        .or_else(|| {
            request
                .get("name")
                .filter(|v| !v.as_str().is_some_and(str::is_empty))
        })
        .or_else(|| request.get("method"));
    let name = tool_value.and_then(Value::as_str);
    let args = request
        .get("arguments")
        .or_else(|| request.get("params"))
        .unwrap_or(&Value::Null);
    let Some(name) = name else {
        return Err(ToolError::new(
            ToolErrorReason::UnknownTool,
            "unknown tool None",
            "UnknownTool",
        ));
    };
    let Some(tool) = McpTool::parse(name) else {
        return Err(ToolError::new(
            ToolErrorReason::UnknownTool,
            format!("unknown tool {}", python_repr(name)),
            "UnknownTool",
        ));
    };
    dispatch_tool(tools, tool, args)
}

/// `handle_mcp(tools, request)` (`server.py:46-91`): the JSON-RPC router.
///   - `initialize` → serverInfo `team_orchestrator` (package version) + echoed protocolVersion.
///   - `tools/list` → `{tools: TOOLS}`.
///   - `tools/call` → run [`dispatch`], wrap through the live
///     `tool_call_result_value` path (`isError` = dispatch returned `Err`); the
///     arg-vs-runtime exception split (`server.py:69-72`) classifies a caught
///     failure into `InvalidToolArguments` vs `InternalRuntimeError`.
///   - `notifications/*` → `Ok(None)` (no frame; **must not** emit to stdout).
///   - unknown method → `-32601` error frame.
/// Returns `Ok(None)` only for the notifications path; every other branch yields a
/// frame.
///
pub fn handle_mcp(
    tools: &TeamOrchestratorTools,
    request: &Value,
) -> Result<Option<RpcResponse>, McpError> {
    let id = rpc_id_from_request(request);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    match RpcMethod::classify(method) {
        RpcMethod::Initialize => {
            let protocol = request
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            let mut result = serde_json::Map::new();
            result.insert(
                "protocolVersion".to_string(),
                Value::String(protocol.to_string()),
            );
            result.insert("capabilities".to_string(), serde_json::json!({"tools": {}}));
            result.insert(
                "serverInfo".to_string(),
                serde_json::json!({"name": "team_orchestrator", "version": env!("CARGO_PKG_VERSION")}),
            );
            Ok(Some(RpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(Value::Object(result)),
                error: None,
            }))
        }
        RpcMethod::ToolsList => Ok(Some(RpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(serde_json::json!({ "tools": tools.captured_team().map_or_else(tools_contract, |team| tools_contract_for(Some(team))) })),
            error: None,
        })),
        RpcMethod::ToolsCall => {
            let params = request.get("params").unwrap_or(&Value::Null);
            if tools
                .binding
                .as_ref()
                .is_ok_and(|b| !b.thread_matches(&params["_meta"]))
            {
                return Ok(Some(RpcResponse {
                    jsonrpc: "2.0".into(),
                    id,
                    result: Some(tool_call_result_value(
                        true,
                        &serde_json::json!({"ok":false,"reason":"caller_thread_mismatch"}),
                    )),
                    error: None,
                }));
            }
            let body = match dispatch(tools, params) {
                Ok(ok) => {
                    let mut value = Value::Object(ok.fields);
                    // A durable receipt is not an MCP failure to retry. Keep
                    // ok=false for the refused live attempt, and the inbox id.
                    let stored_refusal = |row: &Value| {
                        row["stored"] == true
                            && row["live"] == false
                            && row["delivery_error"]
                                .as_str()
                                .is_some_and(|error| error.contains("non_composer:"))
                    };
                    // Broadcasts count stored rows. Never mask a storage failure.
                    let stored_batch = value["results"].as_array().is_some_and(|rows| {
                        value["stored"].as_u64() == Some(rows.len() as u64)
                            && rows.iter().any(stored_refusal)
                    });
                    let durable = stored_batch || stored_refusal(&value);
                    if durable {
                        value["retry_allowed"] = serde_json::json!(false);
                        value["action"] = Value::from(if stored_batch {
                            "Durably stored in all recipient inboxes. Check results for live delivery. Do not resend."
                        } else {
                            "Durably stored in the recipient inbox, not delivered live. Do not resend."
                        });
                    }
                    tool_call_result_value(value["ok"] == false && !durable, &value)
                }
                Err(err) => tool_call_result_value(true, &err.to_envelope()),
            };
            Ok(Some(RpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(body),
                error: None,
            }))
        }
        RpcMethod::Notification(_) => Ok(None),
        RpcMethod::Unknown(method) => Ok(Some(RpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code: -32601,
                message: format!("unknown method '{method}'"),
            }),
        })),
    }
}

/// `main(argv)` (`server.py:114-151`): the stdio process entry. Reads stdin line by
/// line; for `jsonrpc:"2.0"` lines routes via [`handle_mcp`] and writes the response
/// frame (skipping `None`); legacy `{tool,...}` lines go straight to [`dispatch`].
/// **All errors surface as JSON-RPC frames on stdout**; the loop never crashes the
/// process. Returns a [`ServerRunReport`] summarizing the session for tests/daemon.
pub fn main(workspace: &Path, argv: &[String]) -> Result<ServerRunReport, McpError> {
    let _ = argv;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve(workspace, stdin.lock(), stdout.lock(), Some(std::env::current_exe()?))
}

#[cfg(test)]
fn run_stdio_loop<R: BufRead, W: Write>(workspace: &Path, reader: R, writer: W) -> Result<ServerRunReport, McpError> {
    serve(workspace, reader, writer, None)
}

fn serve<R: BufRead, W: Write>(
    workspace: &Path,
    reader: R,
    mut writer: W,
    capture_exe: Option<std::path::PathBuf>,
) -> Result<ServerRunReport, McpError> {
    let canonical = workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf());
    let workspace = canonical.as_path();
    // Verify once before reading RPCs. Only the launch binding crosses the
    // pipe; the transient worker owns the full workspace snapshot and probes.
    let (tools, capture) = if let Some(exe) = capture_exe {
        let mut receipt = Vec::new();
        if run_call(&exe, workspace, None, &mut receipt).map_err(std::io::Error::other)? {
            return Err(std::io::Error::other("MCP binding capture failed").into());
        }
        let binding = read_capture(&receipt)?;
        (
            TeamOrchestratorTools::from_binding(workspace, binding),
            Some(receipt),
        )
    } else {
        (TeamOrchestratorTools::new(workspace), None)
    };
    let mut report = ServerRunReport::default();
    let marker = McpServerLifecycleMarker::new(workspace, &tools);
    marker.write_started();
    let result = run_session(
        &tools,
        reader,
        &mut writer,
        &mut report,
        &marker,
        capture.as_deref(),
    );
    match &result {
        Ok(_) => marker.write_exit("stdin_eof", None),
        Err(error) => marker.write_exit("fatal_error", Some(&error.to_string())),
    }
    result
}

#[cfg(test)]
fn run_stdio_loop_inner<R: BufRead, W: Write>(tools: &TeamOrchestratorTools, reader: R, writer: &mut W,
    report: &mut ServerRunReport, marker: &McpServerLifecycleMarker) -> Result<ServerRunReport, McpError> {
    run_session(tools, reader, writer, report, marker, None)
}

fn run_session<R: BufRead, W: Write>(
    tools: &TeamOrchestratorTools,
    reader: R,
    writer: &mut W,
    report: &mut ServerRunReport,
    marker: &McpServerLifecycleMarker,
    capture: Option<&[u8]>,
) -> Result<ServerRunReport, McpError> {
    let mut initialized = false;
    let mut frame_buf = Vec::new();
    for line in reader.split(b'\n') {
        let line = line?;
        report.requests_read = report.requests_read.saturating_add(1);
        // Invalid UTF-8 is a local parse error, not a transport or worker failure.
        // Publish a business response only once the worker has exited successfully.
        if let (Some(capture), Ok(line)) = (capture, std::str::from_utf8(&line)) {
            #[derive(serde::Deserialize)]
            struct Header { jsonrpc: Option<String>, method: Option<String> }
            let local = serde_json::from_str::<Header>(line).is_ok_and(|h| {
                h.jsonrpc.as_deref() == Some("2.0") && h.method.as_deref() != Some("tools/call")
            });
            if !local {
                let error_frame = match run_call(
                    Path::new("team-agent"),
                    &marker.workspace,
                    Some((capture, line)),
                    &mut frame_buf,
                ) {
                    Ok(error_frame) => {
                        writer.write_all(&frame_buf)?;
                        error_frame
                    }
                    Err(failure) => {
                        // A tool may already have committed a send: never retry the call.
                        #[derive(serde::Deserialize)]
                        struct RequestId {
                            id: RpcId,
                        }
                        let id =
                            serde_json::from_str::<RequestId>(line).map_or(RpcId::Null, |r| r.id);
                        let error = failure.response(id, report.requests_read);
                        serde_json::to_writer(&mut *writer, &error)?;
                        writer.write_all(b"\n")?;
                        true
                    }
                };
                writer.flush()?;
                frame_buf.clear();
                // Reuse normal response capacity, never retain an outlier.
                if frame_buf.capacity() > 512 * 1024 { frame_buf = Vec::new(); }
                if error_frame { report.error_frames = report.error_frames.saturating_add(1); }
                report.responses_written = report.responses_written.saturating_add(1);
                continue;
            }
        }
        let (frame, response_kind) = handle_stdin_line(tools, &line, report)?;
        if let Some(value) = frame {
            let value = crate::redaction::redact_external_value(&value);
            serde_json::to_writer(&mut *writer, &value)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            match response_kind {
                ResponseKind::Initialize => initialized = true,
                ResponseKind::ToolsList => marker.write_tools_list_response_written(initialized),
                ResponseKind::Other => {}
            }
            report.responses_written = report.responses_written.saturating_add(1);
        }
    }
    report.clean_eof = true;
    Ok(report.clone())
}

// Separate a well-formed error response from a worker/transport failure.
const ERROR_FRAME: i32 = 2;

#[derive(Debug, thiserror::Error)]
enum WorkerFailure {
    #[error("MCP tool worker {0}: {1}")]
    Io(&'static str, std::io::Error),
    #[error("MCP tool worker: {0}")]
    Exit(std::process::ExitStatus),
    #[error("incomplete MCP worker frame")]
    Frame,
}

impl WorkerFailure {
    fn response(self, id: RpcId, request_seq: u64) -> Value {
        // Never forward raw errors, worker output or a caller-supplied id into the message.
        let (stage, errno, exit) = match self {
            Self::Io(stage, error) => (stage, error.raw_os_error(), None),
            Self::Exit(status) => ("exit", None, Some(status)),
            Self::Frame => ("frame", None, None),
        };
        let not_started = stage == "spawn";
        let (delivery, hint) = if not_started {
            (
                "not_attempted",
                "Check team-agent on the MCP server's PATH before retrying.",
            )
        } else {
            (
                "unknown",
                "A send may be stored; check the recipient inbox before resending.",
            )
        };
        // Some hosts expose only the message, not JSON-RPC error.data.
        let message = format!(
            "MCP tool worker failed: stage={stage} request_seq={request_seq} delivery={delivery}. {hint}"
        );
        let mut response = error_response_value(id, -32603, message);
        response["error"]["data"] = serde_json::json!({
            "stage": stage, "request_seq": request_seq,
            "errno": errno, "exit_code": exit.and_then(|s| s.code()),
            "stored": not_started.then_some(false), "delivery": delivery,
            "retryable": not_started, "hint": hint
        });
        #[cfg(unix)]
        if let Some(signal) = exit.and_then(|s| std::os::unix::process::ExitStatusExt::signal(&s)) {
            response["error"]["data"]["signal"] = Value::from(signal);
        }
        response
    }
}

fn run_call(
    exe: &Path,
    workspace: &Path,
    call: Option<(&[u8], &str)>,
    frame: &mut Vec<u8>,
) -> Result<bool, WorkerFailure> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(exe);
    crate::layout::worker_env::scrub_command(&mut command);
    let mut child = command
        .arg("mcp-tool-once")
        .arg("--workspace")
        .arg(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| WorkerFailure::Io("spawn", e))?;
    let input = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("missing worker stdin"))
        .and_then(|mut stdin| {
            // Private framing, separate from all RPC arguments. This pins a
            // generation but never grants it: the child verifies it again.
            stdin.write_all(b"\0")?;
            if let Some((capture, line)) = call {
                // The capture frame already includes its newline. Forward it verbatim.
                stdin.write_all(capture)?;
                stdin.write_all(line.as_bytes())?;
            }
            stdin.write_all(b"\n")
        });
    let read = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing worker stdout"))
        .and_then(|mut stdout| stdout.read_to_end(frame));
    let status = child.wait().map_err(|e| WorkerFailure::Io("wait", e))?;
    let error_frame = match status.code() {
        Some(0) => false,
        Some(ERROR_FRAME) => true,
        _ => return Err(WorkerFailure::Exit(status)),
    };
    input.map_err(|e| WorkerFailure::Io("write", e))?;
    read.map_err(|e| WorkerFailure::Io("read", e))?;
    if !frame.ends_with(b"\n") {
        return Err(WorkerFailure::Frame);
    }
    Ok(error_frame)
}

// A running server can invoke a newer worker after an upgrade. Keep the
// original binding object on success and accept the old null receipt as well.
fn write_capture(out: impl Write, capture: &Capture) -> serde_json::Result<()> {
    match capture {
        Ok(binding) => serde_json::to_writer(out, binding),
        Err(reason) => serde_json::to_writer(out, reason),
    }
}

fn read_capture(bytes: &[u8]) -> serde_json::Result<Capture> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum StartCapture {
        Captured(Option<Binding>),
        Refused(CaptureFailure),
    }
    Ok(match serde_json::from_slice(bytes)? {
        StartCapture::Captured(binding) => binding.ok_or(CaptureFailure::Missing),
        StartCapture::Refused(reason) => Err(reason),
    })
}

/// Single request on stdin. No session lifecycle or independent handshake.
pub fn tool_once(workspace: &Path) -> Result<i32, McpError> {
    let mut line = Vec::new();
    let mut stdin = std::io::stdin().lock();
    stdin.read_until(b'\n', &mut line)?;
    if line == b"\0\n" {
        let tools = TeamOrchestratorTools::for_call(workspace);
        let mut out = std::io::stdout().lock();
        write_capture(&mut out, &tools.binding)?;
        out.write_all(b"\n")?;
        out.flush()?;
        return Ok(0);
    }
    let tools = if let Some(header) = line.strip_prefix(b"\0") {
        let binding = read_capture(header)?;
        line.clear();
        stdin.read_until(b'\n', &mut line)?;
        // A standalone invocation cannot supply its own launch receipt.
        #[cfg(unix)]
        if binding.is_ok()
            && crate::platform::process::current_parent_pid().is_none_or(|pid| {
                !crate::platform::argv::names_workspace_mcp_server(pid, workspace)
            })
        {
            return Err(std::io::Error::other("invalid MCP worker parent").into());
        }
        #[cfg(not(unix))]
        if binding.is_ok() {
            return Err(std::io::Error::other("unsupported MCP worker parent").into());
        }
        TeamOrchestratorTools::from_binding(workspace, binding)
    } else {
        TeamOrchestratorTools::for_call(workspace)
    };
    let mut report = ServerRunReport::default();
    let (frame, _) = handle_stdin_line(&tools, &line, &mut report)?;
    if let Some(value) = frame {
        let mut out = std::io::stdout().lock();
        serde_json::to_writer(&mut out, &crate::redaction::redact_external_value(&value))?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(if report.error_frames != 0 {
        ERROR_FRAME
    } else {
        0
    })
}

enum ResponseKind {
    Initialize,
    ToolsList,
    Other,
}

fn handle_stdin_line(
    tools: &TeamOrchestratorTools,
    line: &[u8],
    report: &mut ServerRunReport,
) -> Result<(Option<Value>, ResponseKind), McpError> {
    let request: Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        Err(err) => {
            report.error_frames = report.error_frames.saturating_add(1);
            return Ok((
                Some(error_response_value(
                    RpcId::Null,
                    -32700,
                    format!("parse error: {err}"),
                )),
                ResponseKind::Other,
            ));
        }
    };
    if request.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
        let method = request.get("method").and_then(Value::as_str);
        let valid_id = request.get("id").is_some_and(|id| id.is_string() || id.is_number());
        match handle_mcp(tools, &request)? {
            Some(response) => {
                let kind = match (method, valid_id && response.error.is_none()) {
                    (Some("initialize"), true) => ResponseKind::Initialize,
                    (Some("tools/list"), true) => ResponseKind::ToolsList,
                    _ => ResponseKind::Other,
                };
                if response.error.is_some() {
                    report.error_frames = report.error_frames.saturating_add(1);
                }
                Ok((Some(serde_json::to_value(response)?), kind))
            }
            None => {
                report.notifications_skipped = report.notifications_skipped.saturating_add(1);
                Ok((None, ResponseKind::Other))
            }
        }
    } else {
        let value = match dispatch(tools, &request) {
            Ok(ok) => Value::Object(ok.fields),
            Err(err) => {
                report.error_frames = report.error_frames.saturating_add(1);
                err.to_envelope()
            }
        };
        Ok((Some(value), ResponseKind::Other))
    }
}

fn rpc_id_from_request(request: &Value) -> RpcId {
    match request.get("id") {
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| RpcId::Number(n.clone()), RpcId::Int),
        Some(Value::String(s)) => RpcId::Str(s.clone()),
        _ => RpcId::Null,
    }
}

fn tool_call_result_value(is_error: bool, body: &Value) -> Value {
    let body = crate::redaction::redact_external_value(body);
    let text = json_dumps_default(&body);
    let mut content = serde_json::Map::new();
    content.insert("type".to_string(), Value::String("text".to_string()));
    content.insert("text".to_string(), Value::String(text));
    serde_json::json!({
        "content": [Value::Object(content)],
        "isError": is_error
    })
}

struct McpServerLifecycleMarker {
    workspace: std::path::PathBuf,
    agent_id: Option<String>,
    owner_team_id: Option<String>,
    capture_hint: Option<&'static str>,
    started_at: chrono::DateTime<chrono::Utc>,
    pid: u32,
    ppid: u32,
}

impl McpServerLifecycleMarker {
    fn new(workspace: &Path, tools: &TeamOrchestratorTools) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            agent_id: tools.binding.as_ref().ok().map(|b| b.agent.clone()),
            owner_team_id: tools.binding.as_ref().ok().map(|b| b.team.clone()),
            capture_hint: tools.capture_hint(),
            started_at: chrono::Utc::now(),
            pid: std::process::id(),
            ppid: parent_pid(),
        }
    }

    fn write_started(&self) {
        self.write("mcp.server_started", None, None);
    }

    fn write_tools_list_response_written(&self, initialized: bool) {
        let _ = EventLog::new(&self.workspace).write(
            "mcp.tools_list_response_written",
            serde_json::json!({
                "method": "tools/list",
                "success": true,
                "agent_id": self.agent_id.as_deref(),
                "owner_team_id": self.owner_team_id.as_deref(),
                "workspace": self.workspace.display().to_string(),
                "pid": self.pid,
                "ppid": self.ppid,
                "spawn_epoch": null,
                "spawn_epoch_source": "unavailable",
                "initialize_response_flushed": initialized,
            }),
        );
        #[cfg(unix)]
        if initialized {
            if let (Some(owner), Some(agent)) = (&self.owner_team_id, &self.agent_id) {
                if let Err(reason) = super::readiness::publish(&self.workspace, owner, agent, self.started_at) {
                    self.write("mcp.handshake_receipt_failed", Some(reason), None);
                }
            }
        }
    }

    fn write_exit(&self, reason: &str, error: Option<&str>) {
        self.write("mcp.server_exit", Some(reason), error);
    }

    fn write(&self, event: &str, reason: Option<&str>, error: Option<&str>) {
        let mut fields = serde_json::json!({
            "agent_id": self.agent_id.as_deref(),
            "owner_team_id": self.owner_team_id.as_deref(),
            "workspace": self.workspace.display().to_string(),
            "pid": self.pid,
            "birth_identity": team_agent_contract::host::process::process_birth_identity(self.pid).ok(),
            "ppid": self.ppid,
            "reason": reason,
            "error": error,
        });
        if let Some(hint) = self.capture_hint.filter(|_| event == "mcp.server_started") {
            fields["hint"] = Value::from(hint);
        }
        let _ = EventLog::new(&self.workspace).write(event, fields);
    }
}



// 0.5.x Windows portability Batch 3: parent-pid probe routes through
// `crate::platform::process::current_parent_pid`. Unix uses
// `libc::getppid`; Windows uses Toolhelp32Snapshot. Both return
// `Option<u32>`; the legacy `0` fallback (which would have silently
// degraded MCP metadata + orphan detection on Windows) is gone.
fn parent_pid() -> u32 {
    crate::platform::process::current_parent_pid().unwrap_or(0)
}

fn error_response_value(id: RpcId, code: i64, message: String) -> Value {
    let response = RpcResponse {
        jsonrpc: "2.0".to_string(),
        id,
        result: None,
        error: Some(RpcError { code, message }),
    };
    match serde_json::to_value(response) {
        Ok(value) => value,
        Err(_) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32000,
                "message": "internal runtime error"
            }
        }),
    }
}

fn python_repr(value: &str) -> String {
    if value.contains('\'') && !value.contains('"') {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        format!("'{}'", value.replace('\'', "\\'"))
    }
}

fn tool_contract(tool: McpTool, team: Option<&str>) -> Value {
    let (description, required) = match tool {
        McpTool::SendMessage => (
            "Send a message to a teammate, the leader, or '*' for all other team members. mailbox=true stores durably without live injection; the default is live delivery.",
            vec!["to", "content"],
        ),
        McpTool::ReportResult => (
            "Report task completion with a durable result envelope. Optional presentation routing controls live leader display, not persistence.",
            Vec::new(),
        ),
        McpTool::GetTeamStatus => ("Return machine-readable team status.", Vec::new()),
    };
    serde_json::json!({
        "name": tool.wire_name(),
        "description": team.map_or_else(|| description.to_owned(), |key| format!("{description} Team Agent team: {key}.")),
        "inputSchema": {
            "type": "object",
            "properties": tool_properties(tool),
            "required": required,
            "additionalProperties": false
        }
    })
}

fn tool_properties(tool: McpTool) -> serde_json::Map<String, Value> {
    let mut properties = serde_json::Map::new();
    match tool {
        McpTool::SendMessage => {
            insert_property(
                &mut properties,
                "to",
                string_property("Target agent id, 'leader', or '*' for broadcast."),
            );
            insert_property(&mut properties, "content", string_property("Message body."));
            insert_property(
                &mut properties,
                "mailbox",
                boolean_property(
                    "Set true to store durably without live injection; omit for default live delivery.",
                ),
            );
        }
        McpTool::ReportResult => {
            insert_property(
                &mut properties,
                "envelope",
                object_property("Optional full result envelope."),
            );
            insert_property(
                &mut properties,
                "summary",
                string_property("Short result summary."),
            );
            insert_property(&mut properties, "status", string_property("Result status."));
            insert_property(
                &mut properties,
                "changes",
                array_property("Changed files or artifacts."),
            );
            insert_property(
                &mut properties,
                "tests",
                array_property("Tests or checks performed."),
            );
            insert_property(
                &mut properties,
                "risks",
                array_property("Risks or blockers."),
            );
            insert_property(
                &mut properties,
                "artifacts",
                array_property("Artifact references."),
            );
            insert_property(
                &mut properties,
                "next_actions",
                array_property("Suggested next actions."),
            );
            insert_property(
                &mut properties,
                "task_id",
                string_property("Optional task id override."),
            );
            insert_property(
                &mut properties,
                "agent_id",
                string_property(
                    "Optional reporting agent id; must match the verified server identity.",
                ),
            );
            insert_property(
                &mut properties,
                "presentation",
                presentation_property("Optional durable presentation routing."),
            );
        }
        McpTool::GetTeamStatus => {}
    }
    properties
}

fn insert_property(properties: &mut serde_json::Map<String, Value>, name: &str, schema: Value) {
    properties.insert(name.to_string(), schema);
}

fn string_property(description: &str) -> Value {
    serde_json::json!({"type": "string", "description": description})
}

fn boolean_property(description: &str) -> Value {
    serde_json::json!({"type": "boolean", "description": description})
}

fn object_property(description: &str) -> Value {
    serde_json::json!({"type": "object", "description": description, "additionalProperties": true})
}

fn presentation_property(description: &str) -> Value {
    serde_json::json!({
        "type": "object",
        "description": description,
        "properties": {
            "sink": {"type": "string", "enum": ["leader", "casefile", "silent"]},
            "class": {"type": "string", "enum": [
                "message", "progress", "stage_result", "stage_pass", "bounce",
                "blocking", "final_review", "timeout"
            ]},
            "case_id": {"type": "string"}
        },
        "required": ["sink", "class"],
        "additionalProperties": false
    })
}

fn array_property(description: &str) -> Value {
    serde_json::json!({"type": "array", "description": description, "items": {"type": "object", "additionalProperties": true}})
}

pub(crate) fn dispatch_tool(
    tools: &TeamOrchestratorTools,
    tool: McpTool,
    args: &Value,
) -> ToolResult {
    // Check framework-bound identity before scope resolution or any tool side effect.
    match tool {
        McpTool::SendMessage => {
            tools.validate_identity_argument("send_message", args.get("agent_id"))?;
            if let Some(value) = args
                .get("envelope")
                .and_then(Value::as_object)
                .and_then(|object| object.get("agent_id"))
            {
                tools.validate_identity_argument("send_message", Some(value))?;
            }
        }
        McpTool::ReportResult => {
            tools.validate_report_identity_request(args.get("envelope"), args.get("agent_id"))?
        }
        _ => {}
    }
    tools.validate_rpc_scope_args(tool.wire_name(), args)?;
    match tool {
        McpTool::SendMessage => {
            let content = validate_send_arguments(args)?;
            let target = message_target_from_value(args.get("to"));
            let outcome = tools.send_message_with_presentation(
                &target,
                content,
                None,
                None,
                None,
                args.get("mailbox"),
                args.get("presentation"),
            )?;
            match outcome {
                SendOutcome::Direct(ok) => Ok(ok),
            }
        }
        McpTool::ReportResult => tools.report_result_with_presentation(
            args.get("envelope"),
            args.get("summary").and_then(Value::as_str),
            args.get("status").and_then(Value::as_str),
            args.get("changes")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            args.get("tests")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            args.get("risks")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            args.get("artifacts")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            args.get("next_actions")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            args.get("task_id").and_then(Value::as_str),
            args.get("agent_id").and_then(Value::as_str),
            args.get("presentation"),
        ),
        McpTool::GetTeamStatus => tools.get_team_status(),
    }
}

fn validate_send_arguments(args: &Value) -> Result<&str, ToolError> {
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    TeamOrchestratorTools::validate_send_content(content)?;
    let mut unknown: Vec<_> = args.as_object().into_iter().flat_map(|object| object.keys())
        .map(String::as_str)
        .filter(|key| !matches!(*key, "to" | "content" | "mailbox" | "presentation" | "agent_id"
            | "envelope" | "team" | "team_id" | "owner_team_id" | "owner_team" | "target_team"
            | "scope" | "workspace"))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(ToolError::new(ToolErrorReason::InvalidToolArguments,
            format!("send_message got undeclared argument(s): {}", unknown.join(", ")), "ValueError"));
    }
    Ok(content)
}

fn message_target_from_value(value: Option<&Value>) -> MessageTarget {
    match value {
        Some(Value::String(s)) if s == "*" => MessageTarget::Broadcast,
        Some(Value::String(s)) => MessageTarget::Single(s.clone()),
        Some(Value::Array(items)) => MessageTarget::Fanout(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect(),
        ),
        _ => MessageTarget::Single(String::new()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod e23_lifecycle_marker_tests {
    use super::*;

    fn marker_ws(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ta-rs-mcp-marker-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn stdio_loop_logs_tools_list_after_flush_once_per_response() {
        let ws = marker_ws("tools-list-success");
        let input = std::io::Cursor::new(
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#.to_vec(),
        );
        let mut output = Vec::new();

        let report = run_stdio_loop(&ws, input, &mut output).unwrap();

        assert_eq!(report.responses_written, 2);
        assert_eq!(output.iter().filter(|byte| **byte == b'\n').count(), 2);
        let events = EventLog::new(&ws).tail(0).unwrap();
        let tool_events: Vec<_> = events
            .iter()
            .filter(|event| event["event"] == serde_json::json!("mcp.tools_list_response_written"))
            .collect();
        assert_eq!(tool_events.len(), 2, "one event per successful tools/list response");
        for event in tool_events {
            assert_eq!(event["method"], serde_json::json!("tools/list"));
            assert_eq!(event["success"], serde_json::json!(true));
            assert_eq!(event["workspace"], serde_json::json!(ws.display().to_string()));
            assert_eq!(event["pid"], serde_json::json!(std::process::id()));
            assert_eq!(event["spawn_epoch"], serde_json::Value::Null);
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn stdio_loop_does_not_log_tools_list_when_write_fails() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated stdout write failure"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let ws = marker_ws("tools-list-write-fail");
        let input = std::io::Cursor::new(
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_vec(),
        );
        let error = run_stdio_loop(&ws, input, FailingWriter).expect_err("write must fail");
        assert!(error.to_string().contains("simulated stdout write failure"));
        let events = EventLog::new(&ws).tail(0).unwrap();
        assert!(!events
            .iter()
            .any(|event| event["event"] == serde_json::json!("mcp.tools_list_response_written")));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn stdio_loop_does_not_log_tools_list_when_flush_fails() {
        struct FlushFailWriter(Vec<u8>);
        impl Write for FlushFailWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("simulated stdout flush failure"))
            }
        }

        let ws = marker_ws("tools-list-flush-fail");
        let input = std::io::Cursor::new(
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_vec(),
        );
        let error = run_stdio_loop(&ws, input, FlushFailWriter(Vec::new()))
            .expect_err("flush must fail");
        assert!(error.to_string().contains("simulated stdout flush failure"));
        let events = EventLog::new(&ws).tail(0).unwrap();
        assert!(!events
            .iter()
            .any(|event| event["event"] == serde_json::json!("mcp.tools_list_response_written")));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn stdio_loop_does_not_log_tools_list_for_initialize_or_notification() {
        let ws = marker_ws("tools-list-not-applicable");
        let input = std::io::Cursor::new(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
"#.to_vec(),
        );
        let mut output = Vec::new();

        run_stdio_loop(&ws, input, &mut output).unwrap();

        let events = EventLog::new(&ws).tail(0).unwrap();
        assert!(!events
            .iter()
            .any(|event| event["event"] == serde_json::json!("mcp.tools_list_response_written")));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    fn run_bound_handshake<W: Write>(ws: &Path, input: &str, writer: &mut W) -> Result<ServerRunReport, McpError> {
        let marker = McpServerLifecycleMarker {
            workspace: ws.to_path_buf(), agent_id: Some("worker".into()),
            owner_team_id: Some("owner".into()), capture_hint: None, started_at: chrono::Utc::now(),
            pid: std::process::id(), ppid: parent_pid(),
        };
        run_stdio_loop_inner(&TeamOrchestratorTools::new(ws), std::io::Cursor::new(input.as_bytes()),
            writer, &mut ServerRunReport::default(), &marker)
    }

    #[cfg(unix)]
    fn handshake_receipts(ws: &Path) -> usize {
        std::fs::read_dir(ws.join(".team/runtime/mcp-handshakes"))
            .map(|files| files.filter_map(Result::ok)
                .filter(|file| file.path().extension().is_some_and(|ext| ext == "json")).count())
            .unwrap_or(0)
    }

    #[test]
    #[cfg(unix)]
    fn stdio_handshake_receipt_requires_initialize_and_tools_list_flush() {
        let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
        let tools = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let invalid_initialize = r#"{"jsonrpc":"2.0","method":"initialize"}"#;
        let invalid_tools = r#"{"jsonrpc":"2.0","method":"tools/list"}"#;
        for (tag, requests, expected) in [
            ("init-only", vec![initialize], 0),
            ("list-only", vec![tools], 0),
            ("invalid-init", vec![invalid_initialize, tools], 0),
            ("invalid-list", vec![initialize, invalid_tools], 0),
            ("ready", vec![initialize, tools], 1),
        ] {
            let ws = marker_ws(tag);
            let mut output = Vec::new();
            run_bound_handshake(&ws, &(requests.join("\n") + "\n"), &mut output).unwrap();
            assert_eq!(handshake_receipts(&ws), expected, "{tag}");
            let _ = std::fs::remove_dir_all(ws);
        }
    }

    #[test]
    #[cfg(unix)]
    fn stdio_failed_tools_list_flush_cannot_publish_a_handshake() {
        struct FailSecondFlush(usize);
        impl Write for FailSecondFlush {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { Ok(buf.len()) }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0 += 1;
                if self.0 == 2 { Err(std::io::Error::other("controlled tools/list flush failure")) }
                else { Ok(()) }
            }
        }
        let ws = marker_ws("handshake-flush-failure");
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n";
        assert!(run_bound_handshake(&ws, input, &mut FailSecondFlush(0)).is_err());
        assert_eq!(handshake_receipts(&ws), 0);
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn stdio_loop_writes_started_and_stdin_eof_exit_markers() {
        let ws = marker_ws("eof");
        let input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::new();

        let report = run_stdio_loop(&ws, input, &mut output).unwrap();

        assert!(report.clean_eof);
        assert!(output.is_empty(), "empty stdin must not write stdout");
        let events = EventLog::new(&ws).tail(0).unwrap();
        assert_eq!(events.len(), 2, "started + stdin_eof exit events");
        assert_eq!(events[0]["event"], serde_json::json!("mcp.server_started"));
        assert_eq!(events[1]["event"], serde_json::json!("mcp.server_exit"));
        assert_eq!(events[1]["reason"], serde_json::json!("stdin_eof"));
        assert_eq!(
            events[1]["workspace"],
            serde_json::json!(ws.display().to_string())
        );
        assert_eq!(events[1]["pid"], serde_json::json!(std::process::id()));
        assert!(events[1].get("ppid").is_some());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn stdio_loop_writes_fatal_error_marker_before_returning_io_error() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated stdout failure"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let ws = marker_ws("fatal");
        let input =
            std::io::Cursor::new(br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.to_vec());

        let err = run_stdio_loop(&ws, input, FailingWriter).expect_err("writer failure");

        assert!(err.to_string().contains("simulated stdout failure"));
        let events = EventLog::new(&ws).tail(0).unwrap();
        assert_eq!(events[0]["event"], serde_json::json!("mcp.server_started"));
        assert_eq!(events[1]["event"], serde_json::json!("mcp.server_exit"));
        assert_eq!(events[1]["reason"], serde_json::json!("fatal_error"));
        assert!(events[1]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("simulated stdout failure"));
        let _ = std::fs::remove_dir_all(&ws);
    }
}
