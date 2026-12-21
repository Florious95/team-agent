use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct FakeAppServerScript {
    pub user_agent: Option<String>,
    pub thread_id: String,
    pub session_id: String,
    pub cwd: String,
    pub resume_error: Option<String>,
    pub turn_error: Option<String>,
    pub turn_status: String,
    /// The thread is loaded by this server (`thread/loaded/list`, `thread/read`).
    pub loaded: bool,
    /// Another process holds the only writer: `thread/resume` fails as codex 0.179.0 does.
    pub writer_elsewhere: bool,
    /// A turn is in progress: like codex 0.179.0, `turn/start` succeeds and steers it.
    pub active_turn: Option<String>,
}

impl FakeAppServerScript {
    pub(crate) fn happy(thread_id: &str, session_id: &str, cwd: &str) -> Self {
        Self {
            user_agent: Some("codex-appserver-team-agent-test/0.139.0".to_string()),
            thread_id: thread_id.to_string(),
            session_id: session_id.to_string(),
            cwd: cwd.to_string(),
            resume_error: None,
            turn_error: None,
            turn_status: "inProgress".to_string(),
            loaded: true,
            writer_elsewhere: false,
            active_turn: None,
        }
    }
}

pub(crate) struct FakeAppServer {
    endpoint: String,
    path: PathBuf,
    received_turns: Arc<Mutex<Vec<Value>>>,
    #[allow(dead_code)] // read by M39 integration tests, not by every includer
    received: Arc<Mutex<Vec<Value>>>,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeAppServer {
    pub(crate) fn start(tag: &str, script: FakeAppServerScript) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/taas-{}-{id}-{tag}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let received_turns = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicBool::new(true));
        let thread_turns = Arc::clone(&received_turns);
        let thread_received = Arc::clone(&received);
        let thread_running = Arc::clone(&running);
        let thread_path = path.clone();
        let handle = std::thread::spawn(move || {
            while thread_running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = handle_connection(
                            &mut stream,
                            &script,
                            &thread_turns,
                            &thread_received,
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let _ = std::fs::remove_file(thread_path);
        });
        Self {
            endpoint: format!("unix://{}", path.display()),
            path,
            received_turns,
            received,
            running,
            handle: Some(handle),
        }
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn path(&self) -> &PathBuf {
        &self.path
    }

    pub(crate) fn received_turns(&self) -> Vec<Value> {
        self.received_turns.lock().unwrap().clone()
    }

    /// Every client frame in arrival order (requests and notifications).
    #[allow(dead_code)]
    pub(crate) fn received(&self) -> Vec<Value> {
        self.received.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub(crate) fn methods(&self) -> Vec<String> {
        self.received()
            .iter()
            .filter_map(|frame| {
                frame
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }
}

impl Drop for FakeAppServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn handle_connection(
    stream: &mut UnixStream,
    script: &FakeAppServerScript,
    turns: &Arc<Mutex<Vec<Value>>>,
    received: &Arc<Mutex<Vec<Value>>>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    read_http_upgrade(stream)?;
    stream.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: test\r\n\r\n",
    )?;
    while let Some(frame) = read_ws_text(stream)? {
        let value: Value = match serde_json::from_str(&frame) {
            Ok(value) => value,
            Err(_) => continue,
        };
        received.lock().unwrap().push(value.clone());
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
        let Some(id) = value.get("id").cloned() else {
            continue; // notifications such as `initialized` have no reply
        };
        match respond(method, &value, script, turns) {
            Ok(result) => write_ws_text(stream, &json!({"id": id, "result": result}).to_string())?,
            Err(message) => write_ws_text(
                stream,
                &json!({"id": id, "error": {"code": -32600, "message": message}}).to_string(),
            )?,
        }
    }
    Ok(())
}

/// Replies modelled on the codex 0.179.0 app-server observed in M39 Stage 1.
fn respond(
    method: &str,
    value: &Value,
    script: &FakeAppServerScript,
    turns: &Arc<Mutex<Vec<Value>>>,
) -> Result<Value, String> {
    let thread = json!({
        "id": script.thread_id,
        "sessionId": script.session_id,
        "cwd": script.cwd,
        "ephemeral": false,
        "cliVersion": "0.179.0",
        "status": if script.active_turn.is_some() {
            json!({"type": "active", "activeFlags": []})
        } else {
            json!({"type": "idle"})
        },
        "turns": []
    });
    let params = value.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let mut result = serde_json::Map::new();
            result.insert("codexHome".to_string(), json!("/tmp/codex-home"));
            result.insert("platformFamily".to_string(), json!("unix"));
            result.insert("platformOs".to_string(), json!("macos"));
            if let Some(user_agent) = &script.user_agent {
                result.insert("userAgent".to_string(), json!(user_agent));
            }
            Ok(Value::Object(result))
        }
        "thread/resume" if script.writer_elsewhere => Err(format!(
            "thread {} already has an active writer",
            script.thread_id
        )),
        "thread/resume" => match &script.resume_error {
            Some(message) => Err(message.clone()),
            None => Ok(json!({
                "cwd": script.cwd,
                "thread": {
                    "id": script.thread_id,
                    "sessionId": script.session_id,
                    "cwd": script.cwd,
                    "ephemeral": false
                }
            })),
        },
        "thread/loaded/list" => {
            let data = if script.loaded {
                vec![script.thread_id.clone()]
            } else {
                vec![]
            };
            Ok(json!({"data": data, "nextCursor": null}))
        }
        "thread/read" if script.loaded => Ok(json!({"thread": thread})),
        "thread/read" => Err(format!("thread not loaded: {}", script.thread_id)),
        "thread/queue/add" => {
            turns.lock().unwrap().push(value.clone());
            Ok(json!({"queuedSubmission": {
                "id": "queued-test",
                "input": params.get("input").cloned().unwrap_or(json!([])),
                "clientUserMessageId": params.get("clientUserMessageId").cloned().unwrap_or(Value::Null),
                "responsesapiClientMetadata": null
            }}))
        }
        "thread/queue/list" => Ok(json!({"data": [], "nextCursor": null})),
        "turn/start" => {
            turns.lock().unwrap().push(value.clone());
            if let Some(message) = &script.turn_error {
                return Err(message.clone());
            }
            // A busy thread accepts turn/start and steers the active turn.
            let id = script
                .active_turn
                .clone()
                .unwrap_or_else(|| "turn-test".to_string());
            Ok(json!({"turn": {"id": id, "status": script.turn_status}}))
        }
        other => Err(format!("Invalid request: unknown variant `{other}`")),
    }
}

fn read_http_upgrade(stream: &mut UnixStream) -> std::io::Result<()> {
    let mut data = Vec::new();
    let mut buf = [0u8; 1];
    while !data.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut buf)?;
        data.push(buf[0]);
    }
    Ok(())
}

fn read_ws_text(stream: &mut UnixStream) -> std::io::Result<Option<String>> {
    let mut header = [0u8; 2];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    }
    let opcode = header[0] & 0x0f;
    if opcode == 0x8 {
        return Ok(None);
    }
    let masked = header[1] & 0x80 != 0;
    let mut len = u64::from(header[1] & 0x7f);
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext)?;
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext);
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; usize::try_from(len).unwrap_or(0)];
    stream.read_exact(&mut payload)?;
    if masked {
        for (idx, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[idx % 4];
        }
    }
    Ok(Some(String::from_utf8_lossy(&payload).to_string()))
}

fn write_ws_text(stream: &mut UnixStream, text: &str) -> std::io::Result<()> {
    let payload = text.as_bytes();
    let mut frame = vec![0x81];
    if payload.len() < 126 {
        frame.push(payload.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}
