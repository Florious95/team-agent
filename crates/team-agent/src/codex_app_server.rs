//! Minimal Codex app-server Unix-socket WebSocket client for leader delivery.
//!
//! 0.5.x Windows portability Batch 1: this client is fundamentally
//! Unix-only (`UnixStream` WebSocket handshake, uid/mode socket
//! ownership check). On Windows we still expose the same public API
//! surface so `messaging/delivery.rs`, `cli/send.rs`, `cli/named_address.rs`,
//! `leader/lease.rs` compile identically. Windows implementations of
//! `attach_probe` returns
//! `AppServerError::SocketUnreachable("codex_app_server unix socket not supported on this platform (Windows)")`
//! (N38 three-line typed unsupported: code+reason+action are baked into
//! `AppServerError::code()` and the `Display` impl). Truth source:
//! `.team/artifacts/0.5.x-windows-portability-survey-design.md` §Batch 1.
//!
//! Portable pieces below (types, JSON helpers) stay unconditional so
//! `receiver_is_app_server` / `binding_from_receiver` work identically
//! everywhere.

use serde_json::{json, Value};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppServerBinding {
    pub socket: String,
    pub thread_id: String,
    pub session_id: String,
    pub cwd: String,
    pub cli_version: String,
    pub bound_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppServerError {
    SocketUnreachable(String),
    SocketOwnershipInvalid(String),
    ThreadNotLive(String),
    LeaderBusy(String),
    ApprovalUnsupported(String),
    ProtocolMismatch(String),
    MissingUserAgent,
    Io(String),
    Json(String),
}

impl AppServerError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::SocketUnreachable(_) => "socket_unreachable",
            Self::SocketOwnershipInvalid(_) => "socket_ownership_invalid",
            Self::ThreadNotLive(_) => "thread_not_live",
            Self::LeaderBusy(_) => "leader_busy",
            Self::ApprovalUnsupported(_) => "approval_unsupported",
            Self::ProtocolMismatch(_) => "protocol_mismatch",
            Self::MissingUserAgent => "protocol_mismatch_missing_user_agent",
            Self::Io(_) => "io_error",
            Self::Json(_) => "json_error",
        }
    }
}

impl std::fmt::Display for AppServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SocketUnreachable(msg)
            | Self::SocketOwnershipInvalid(msg)
            | Self::ThreadNotLive(msg)
            | Self::LeaderBusy(msg)
            | Self::ApprovalUnsupported(msg)
            | Self::ProtocolMismatch(msg)
            | Self::Io(msg)
            | Self::Json(msg) => write!(f, "{}:{msg}", self.code()),
            Self::MissingUserAgent => f.write_str(self.code()),
        }
    }
}

impl std::error::Error for AppServerError {}

#[cfg(unix)]
pub fn attach_probe(endpoint: &str, thread_id: &str) -> Result<AppServerBinding, AppServerError> {
    inspect_endpoint(endpoint, thread_id).map(|(binding, _)| binding)
}

#[cfg(unix)]
pub(crate) fn inspect_endpoint(
    endpoint: &str,
    thread_id: &str,
) -> Result<(AppServerBinding, Value), AppServerError> {
    let before = check_socket_ownership(endpoint)?;
    let mut client = AppServerClient::connect(&before.0)?;
    let peer = crate::structured::identity::peer(&client.stream)
        .map_err(AppServerError::SocketOwnershipInvalid)?;
    let birth = crate::lifecycle::carrier::birth_identity(peer)
        .ok_or_else(|| AppServerError::SocketOwnershipInvalid("missing peer identity".into()))?;
    if check_socket_ownership(endpoint)? != before {
        return Err(AppServerError::SocketOwnershipInvalid(
            "endpoint changed".into(),
        ));
    }
    let user_agent = client.initialize()?;
    let resume = client.inspect(thread_id)?;
    if check_socket_ownership(endpoint)? != before
        || crate::lifecycle::carrier::birth_identity(peer).as_ref() != Some(&birth)
    {
        return Err(AppServerError::SocketOwnershipInvalid(
            "peer changed".into(),
        ));
    }
    Ok((
        AppServerBinding {
            socket: endpoint.to_string(),
            thread_id: resume.thread_id,
            session_id: resume.session_id,
            cwd: resume.cwd,
            cli_version: user_agent,
            bound_at: chrono::Utc::now().to_rfc3339(),
        },
        json!([before.1, peer, birth]),
    ))
}

/// Batch 1 Windows N38 typed-unsupported stub. Callers see the same
/// `AppServerError` shape as Unix — no silent success, no panic.
#[cfg(not(unix))]
pub fn attach_probe(_endpoint: &str, _thread_id: &str) -> Result<AppServerBinding, AppServerError> {
    Err(AppServerError::SocketUnreachable(
        "codex_app_server unix-socket client not supported on this platform \
         (Windows); use codex CLI stdio or ConPTY worker delivery instead"
            .to_string(),
    ))
}

pub fn binding_from_receiver(receiver: &Value) -> Result<AppServerBinding, AppServerError> {
    let app = receiver
        .get("app_server")
        .ok_or_else(|| AppServerError::ProtocolMismatch("missing app_server".to_string()))?;
    Ok(AppServerBinding {
        socket: required_str(app, "socket")?.to_string(),
        thread_id: required_str(app, "thread_id")?.to_string(),
        session_id: required_str(app, "session_id")?.to_string(),
        cwd: required_str(app, "cwd")?.to_string(),
        cli_version: required_str(app, "cli_version")?.to_string(),
        bound_at: required_str(app, "bound_at")?.to_string(),
    })
}

/// An unloaded thread can still have a live writer elsewhere.
pub(crate) fn recorded_thread_may_be_live(socket: &str, thread: &str) -> bool {
    match attach_probe(socket, thread) {
        #[cfg(unix)]
        Err(AppServerError::SocketUnreachable(_)) => !socket_path(socket).is_ok_and(|path| {
            UnixStream::connect(path).is_err_and(|e| {
                matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                )
            })
        }),
        _ => true,
    }
}

pub fn receiver_is_app_server(receiver: &Value) -> bool {
    receiver.get("transport_kind").and_then(Value::as_str) == Some("codex_app_server")
        || receiver.get("mode").and_then(Value::as_str) == Some("codex_app_server")
}

fn required_str<'a>(value: &'a Value, field: &str) -> Result<&'a str, AppServerError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| AppServerError::ProtocolMismatch(format!("missing {field}")))
}

#[cfg(unix)]
fn check_socket_ownership(endpoint: &str) -> Result<(PathBuf, Value), AppServerError> {
    use AppServerError::SocketOwnershipInvalid as Invalid;
    let path = socket_path(endpoint)?;
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|e| AppServerError::SocketUnreachable(format!("{}:{e}", path.display())))?;
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(Invalid(format!(
            "socket owner uid {} != current uid {uid}",
            meta.uid()
        )));
    }
    if meta.file_type().is_symlink() {
        // Codex publishes a short daemon socket through an owned alias.
        // Pin both inodes across connect/inspect, and never dial through a link.
        let parent = |p: &Path| {
            p.parent()
                .and_then(|dir| dir.canonicalize().ok())
                .filter(|dir| {
                    std::fs::symlink_metadata(dir).is_ok_and(|m| {
                        m.is_dir()
                            && ((m.uid() == uid && m.mode() & 0o022 == 0)
                                || (m.uid() == 0 && m.mode() & 0o1000 != 0))
                    })
                })
                .ok_or_else(|| Invalid("unsafe socket directory".into()))
        };
        parent(&path)?;
        let target =
            std::fs::read_link(&path).map_err(|_| Invalid("cannot read socket alias".into()))?;
        if !target.is_absolute() {
            return Err(Invalid("relative socket alias".into()));
        }
        let resolved = parent(&target)?.join(
            target
                .file_name()
                .ok_or_else(|| Invalid("missing socket name".into()))?,
        );
        let actual = std::fs::symlink_metadata(&resolved)
            .map_err(|_| Invalid("socket alias target missing".into()))?;
        if !actual.file_type().is_socket() || actual.uid() != uid || actual.mode() & 0o7777 != 0o600
        {
            return Err(Invalid(
                "expected owned 0600 Unix socket behind alias".into(),
            ));
        }
        return Ok((
            resolved,
            json!([meta.dev(), meta.ino(), actual.dev(), actual.ino()]),
        ));
    }
    if !meta.file_type().is_socket() {
        return Err(Invalid(format!("not a unix socket: {}", path.display())));
    }
    if meta.permissions().mode() & 0o002 != 0 {
        return Err(Invalid(format!(
            "socket is world-writable: {}",
            path.display()
        )));
    }
    Ok((path, json!([meta.dev(), meta.ino()])))
}

#[cfg(unix)]
fn socket_path(endpoint: &str) -> Result<PathBuf, AppServerError> {
    let raw = endpoint.strip_prefix("unix://").unwrap_or(endpoint);
    if raw.is_empty() {
        return Err(AppServerError::SocketUnreachable(
            "missing unix socket path".to_string(),
        ));
    }
    Ok(PathBuf::from(raw))
}

#[cfg(unix)]
struct ThreadResume {
    thread_id: String,
    session_id: String,
    cwd: String,
}

#[cfg(unix)]
struct AppServerClient {
    stream: UnixStream,
    next_id: u64,
}

#[cfg(unix)]
impl AppServerClient {
    fn connect(path: &Path) -> Result<Self, AppServerError> {
        let mut stream = UnixStream::connect(path)
            .map_err(|e| AppServerError::SocketUnreachable(format!("{}:{e}", path.display())))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| AppServerError::Io(e.to_string()))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| AppServerError::Io(e.to_string()))?;
        let request = concat!(
            "GET / HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Upgrade: websocket\r\n",
            "Connection: Upgrade\r\n",
            "Sec-WebSocket-Key: dGVhbS1hZ2VudC1jb2RleA==\r\n",
            "Sec-WebSocket-Version: 13\r\n",
            "\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| AppServerError::Io(e.to_string()))?;
        let response = read_http_response(&mut stream)?;
        if !response.starts_with("HTTP/1.1 101") && !response.starts_with("HTTP/1.0 101") {
            return Err(AppServerError::ProtocolMismatch(format!(
                "websocket upgrade failed: {}",
                response.lines().next().unwrap_or("")
            )));
        }
        Ok(Self { stream, next_id: 1 })
    }

    fn initialize(&mut self) -> Result<String, AppServerError> {
        let result = self.request(json!({
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "codex-appserver-team-agent",
                    "title": "Team Agent",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "experimentalApi": true,
                    "requestAttestation": false
                }
            }
        }))?;
        let user_agent = result
            .get("userAgent")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or(AppServerError::MissingUserAgent)?;
        self.notify(json!({"method":"initialized"}))?;
        Ok(user_agent.to_owned())
    }

    fn inspect(&mut self, thread_id: &str) -> Result<ThreadResume, AppServerError> {
        let mut cursor = Value::Null;
        for _ in 0..64 {
            let page =
                self.request(json!({"method":"thread/loaded/list","params":{"cursor":cursor}}))?;
            let ids = page["data"]
                .as_array()
                .ok_or_else(|| AppServerError::ProtocolMismatch("missing loaded list".into()))?;
            if ids.iter().any(|id| id == thread_id) {
                return self.read_thread(thread_id);
            }
            if page["nextCursor"].is_null() {
                return Err(AppServerError::ThreadNotLive(thread_id.into()));
            }
            if !page["nextCursor"].is_string() || page["nextCursor"] == cursor {
                break;
            }
            cursor = page["nextCursor"].clone();
        }
        Err(AppServerError::ProtocolMismatch(
            "invalid loaded list cursor".into(),
        ))
    }

    fn read_thread(&mut self, thread_id: &str) -> Result<ThreadResume, AppServerError> {
        let result = self.request(
            json!({"method":"thread/read","params":{"threadId":thread_id,"includeTurns":false}}),
        )?;
        let thread = result
            .get("thread")
            .ok_or_else(|| AppServerError::ProtocolMismatch("missing thread".to_string()))?;
        let actual_thread_id = required_str(thread, "id")?.to_string();
        let session_id = required_str(thread, "sessionId")?.to_string();
        let cwd = result
            .get("cwd")
            .and_then(Value::as_str)
            .or_else(|| thread.get("cwd").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppServerError::ProtocolMismatch("missing cwd".to_string()))?
            .to_string();
        if actual_thread_id != thread_id
            || !Path::new(&cwd).is_absolute()
            || thread["cwd"].as_str().is_some_and(|p| p != cwd)
        {
            return Err(AppServerError::ProtocolMismatch(
                "thread or cwd mismatch".into(),
            ));
        }
        Ok(ThreadResume {
            thread_id: actual_thread_id,
            session_id,
            cwd,
        })
    }

    fn notify(&mut self, mut payload: Value) -> Result<(), AppServerError> {
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("id");
        }
        write_ws_text(&mut self.stream, &payload.to_string())
    }

    fn request(&mut self, mut payload: Value) -> Result<Value, AppServerError> {
        let method = payload
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("id".to_string(), json!(id));
        }
        write_ws_text(&mut self.stream, &payload.to_string())?;
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if std::time::Instant::now() >= until {
                return Err(AppServerError::Io("response timeout".into()));
            }
            let frame = read_ws_text(&mut self.stream)?;
            let value: Value = serde_json::from_str(&frame)
                .map_err(|e| AppServerError::Json(format!("{e}: {frame}")))?;
            if let Some(method) = value.get("method").and_then(Value::as_str) {
                if let Some(id) = value.get("id") {
                    write_ws_text(
                        &mut self.stream,
                        &json!({"id":id,"error":{"code":-32601,"message":"unsupported request"}})
                            .to_string(),
                    )?;
                }
                if is_approval_method(method) {
                    return Err(AppServerError::ApprovalUnsupported(method.to_string()));
                }
                continue;
            }
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("app-server request failed")
                    .to_string();
                return if message.to_ascii_lowercase().contains("active writer") {
                    Err(AppServerError::LeaderBusy(message))
                } else {
                    Err(AppServerError::ProtocolMismatch(format!(
                        "{method} failed: {message}"
                    )))
                };
            }
            return value
                .get("result")
                .cloned()
                .ok_or_else(|| AppServerError::ProtocolMismatch("missing result".to_string()));
        }
    }
}

#[cfg(unix)]
fn is_approval_method(method: &str) -> bool {
    method.contains("requestApproval")
        || method.contains("requestUserInput")
        || method.contains("elicitation/request")
}

#[cfg(unix)]
fn read_http_response(stream: &mut UnixStream) -> Result<String, AppServerError> {
    let mut data = Vec::new();
    let mut buf = [0u8; 1];
    while !data.ends_with(b"\r\n\r\n") {
        stream
            .read_exact(&mut buf)
            .map_err(|e| AppServerError::Io(e.to_string()))?;
        data.push(buf[0]);
        if data.len() > 64 * 1024 {
            return Err(AppServerError::ProtocolMismatch(
                "oversized websocket handshake".to_string(),
            ));
        }
    }
    Ok(String::from_utf8_lossy(&data).to_string())
}

#[cfg(unix)]
fn write_ws_text(stream: &mut UnixStream, text: &str) -> Result<(), AppServerError> {
    let payload = text.as_bytes();
    let mut frame = vec![0x81];
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    let mask = [0x54, 0x41, 0x47, 0x54];
    frame.extend_from_slice(&mask);
    for (idx, byte) in payload.iter().enumerate() {
        frame.push(*byte ^ mask[idx % 4]);
    }
    stream
        .write_all(&frame)
        .map_err(|e| AppServerError::Io(e.to_string()))
}

#[cfg(unix)]
fn read_ws_text(stream: &mut UnixStream) -> Result<String, AppServerError> {
    loop {
        let mut header = [0u8; 2];
        stream
            .read_exact(&mut header)
            .map_err(|e| AppServerError::Io(e.to_string()))?;
        let opcode = header[0] & 0x0f;
        if opcode == 0x8 {
            return Err(AppServerError::ProtocolMismatch(
                "websocket closed".to_string(),
            ));
        }
        let masked = header[1] & 0x80 != 0;
        let mut len = u64::from(header[1] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            stream
                .read_exact(&mut ext)
                .map_err(|e| AppServerError::Io(e.to_string()))?;
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream
                .read_exact(&mut ext)
                .map_err(|e| AppServerError::Io(e.to_string()))?;
            len = u64::from_be_bytes(ext);
        }
        let mut mask = [0u8; 4];
        if masked {
            stream
                .read_exact(&mut mask)
                .map_err(|e| AppServerError::Io(e.to_string()))?;
        }
        let size = usize::try_from(len).map_err(|_| {
            AppServerError::ProtocolMismatch("websocket frame too large".to_string())
        })?;
        if size > crate::structured::protocol::MAX {
            return Err(AppServerError::ProtocolMismatch(
                "oversized websocket frame".into(),
            ));
        }
        let mut payload = vec![0u8; size];
        stream
            .read_exact(&mut payload)
            .map_err(|e| AppServerError::Io(e.to_string()))?;
        if masked {
            for (idx, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[idx % 4];
            }
        }
        if opcode == 0x1 {
            return Ok(String::from_utf8_lossy(&payload).to_string());
        }
    }
}

#[cfg(unix)]
use crate::structured::{queue::Pipe, Probe};

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct Conversation {
    pending: Option<String>,
    thread: String,
    session: String,
    cwd: PathBuf,
    model: String,
}

#[cfg(unix)]
fn native(pipe: &Pipe, method: &str, params: Value) -> Result<Value, String> {
    let response = pipe.call(json!({"method":method,"params":params}), None)?;
    if response["error"]["message"]
        .as_str()
        .is_some_and(|s| s.to_ascii_lowercase().contains("active writer"))
    {
        return Err("leader_busy: active writer elsewhere".into());
    }
    response["result"]
        .as_object()
        .map(|_| response["result"].clone())
        .ok_or_else(|| format!("codex app-server: {method} not acknowledged"))
}

#[cfg(unix)]
impl Conversation {
    pub(crate) fn open(pipe: &Pipe, mut params: Value) -> Result<Self, String> {
        let hello = native(
            pipe,
            "initialize",
            json!({"clientInfo":{"name":"team_agent","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}),
        )?;
        required_str(&hello, "userAgent").map_err(|e| e.to_string())?;
        pipe.notify(json!({"method":"initialized"}))?;
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        params["cwd"] = json!(cwd);
        let method = if params["threadId"].is_string() {
            "thread/resume"
        } else {
            "thread/start"
        };
        let result = native(pipe, method, params.clone())?;
        let thread = &result["thread"];
        let field = |row: &Value, key: &str| {
            required_str(row, key)
                .map(str::to_owned)
                .map_err(|e| e.to_string())
        };
        let id = field(thread, "id")?;
        let model = field(&result, "model")?;
        if params["threadId"].as_str().is_some_and(|v| v != id)
            || params["model"].as_str().is_some_and(|v| v != model)
            || thread["cwd"] != params["cwd"]
            || result.get("cwd").is_some_and(|v| v != &params["cwd"])
        {
            return Err("codex app-server: wrong thread, cwd or model".into());
        }
        pipe.pin(&id)?;
        Ok(Self {
            pending: None,
            thread: id,
            session: field(thread, "sessionId")?,
            cwd,
            model,
        })
    }

    pub(crate) fn probe(&self, pipe: &Pipe, pid: u32) -> Result<Probe, String> {
        let result = native(
            pipe,
            "thread/read",
            json!({"threadId":self.thread,"includeTurns":false}),
        )?;
        let thread = &result["thread"];
        if thread["id"] != self.thread
            || thread["sessionId"] != self.session
            || thread["cwd"] != json!(self.cwd)
        {
            return Err("codex app-server: thread changed".into());
        }
        let busy = thread["status"]["type"] != "idle";
        Ok(Probe {
            session_id: self.thread.clone(),
            session_file: thread["path"].as_str().map(PathBuf::from),
            cwd: self.cwd.clone(),
            model: Some(self.model.clone()),
            is_streaming: busy,
            is_compacting: false,
            pending_message_count: 0,
            pi_pid: pid,
            relay_pid: std::process::id(),
        })
    }
    pub(crate) fn follow_up(&self, text: &str, rid: &str) -> Value {
        json!({"method":"thread/queue/add","params":{"threadId":self.thread,"clientUserMessageId":rid,"input":[{"type":"text","text":text,"text_elements":[]}]}})
    }
}

#[cfg(unix)]
use team_agent_contract::structured::{Dialect, Event};

#[cfg(unix)]
impl Dialect for Conversation {
    fn open(&mut self) -> Vec<Value> {
        vec![]
    }
    fn submit(&mut self, token: &str, text: &str) -> Result<Vec<Value>, String> {
        self.pending = Some(token.into());
        Ok(vec![self.follow_up(text, token)])
    }
    fn idle(&self) -> bool {
        self.pending.is_none()
    }
    fn kind(&self, frame: &Value) -> &'static str {
        crate::structured::native_kind(frame)
    }
    fn receive(&mut self, frame: &Value) -> Result<Vec<Event>, String> {
        let Some(token) = self.pending.take() else {
            return Ok(vec![]);
        };
        if frame.get("error").is_some() {
            Ok(vec![Event::Rejected {
                token,
                reason: "rejected".into(),
            }])
        } else if queued(frame, &token) {
            Ok(vec![Event::Accepted { token }])
        } else {
            Err("uncertain".into())
        }
    }
}

#[cfg(unix)]
impl crate::structured::host::NativeQueue for Conversation {
    fn ticket(&self) -> Box<dyn crate::structured::host::NativeQueue> {
        Box::new(self.clone())
    }
    fn refresh_before_submit(&self) -> bool {
        true
    }
    fn worker_front(&self, value: &Value) -> bool {
        value["method"] == "thread/read"
    }
    fn initial(&self, pipe: &Pipe, pid: u32) -> Result<Probe, String> {
        self.probe(pipe, pid)
    }
    fn probe(
        &self,
        pipe: &Pipe,
        pid: u32,
        _agent: &str,
        verify: &dyn Fn() -> Result<crate::direct_delivery::Directory, String>,
    ) -> Result<Probe, String> {
        let probe = self.probe(pipe, pid)?;
        verify()?;
        Ok(probe)
    }
    fn disposition(&self, _reply: &Value) -> Result<String, String> {
        Ok("queued".into())
    }
}

#[cfg(unix)]
pub(crate) fn thread_options(tail: &[String]) -> Result<Value, String> {
    let mut params = json!({});
    for arg in tail {
        for (key, name) in [
            ("developer_instructions=", "developerInstructions"),
            ("model=", "model"),
        ] {
            if let Some(raw) = arg.strip_prefix(key) {
                params[name] = serde_json::from_str::<String>(raw)
                    .map(Value::String)
                    .map_err(|_| "invalid Codex thread option")?;
            }
        }
    }
    Ok(params)
}

#[cfg(unix)]
pub(crate) fn queued(reply: &Value, rid: &str) -> bool {
    let queued = &reply["result"]["queuedSubmission"];
    queued["clientUserMessageId"] == rid && queued["id"].as_str().is_some_and(|id| !id.is_empty())
}

#[cfg(unix)]
pub(crate) fn check_front(request: &Value, thread: &str) -> Result<(), String> {
    if request["params"]["threadId"] != thread
        || !matches!(
            request["method"].as_str(),
            Some("thread/read" | "thread/queue/add" | "thread/queue/list")
        )
    {
        return Err("codex app-server: request outside pinned conversation".into());
    }
    Ok(())
}
