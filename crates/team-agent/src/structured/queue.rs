//! One writer owns native stdin. stdout never waits for that writer, a frontend,
//! the filesystem, tmux, or a control request to finish.
use super::{protocol, Result, FAILED, TIMEOUT};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::process::{ChildStdin, ChildStdout};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc::{self, SyncSender},
    Arc, Mutex, MutexGuard,
};
use std::thread;
use std::time::{Duration, Instant};

const BUDGET: usize = 32 * 1024 * 1024;
const MAX_PENDING: usize = 1024;
type Ack = SyncSender<Result<Value>>;
type Before = Box<dyn FnOnce() -> Result<()> + Send>;

struct Packet {
    bytes: Vec<u8>,
    used: Arc<AtomicUsize>,
}
impl Packet {
    fn new(value: &Value, used: &Arc<AtomicUsize>) -> Result<Self> {
        let bytes = protocol::frame(value)?;
        used.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n + bytes.len() <= BUDGET).then_some(n + bytes.len())
        })
        .map_err(|_| "pi_rpc: queue full")?;
        Ok(Self {
            bytes,
            used: used.clone(),
        })
    }
}
impl Drop for Packet {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes.len(), Ordering::Relaxed);
    }
}

struct Front {
    connection: u64,
    stream: UnixStream,
    output: SyncSender<Packet>,
    bytes: Arc<AtomicUsize>,
    ui: HashSet<String>,
}
impl Drop for Front {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

enum Origin {
    Internal(Ack),
    Front(u64, Option<Value>),
}

struct Pending {
    command: String,
    origin: Origin,
}
struct Frame {
    packet: Packet,
    id: Option<String>,
    before: Option<Before>,
    expires: Instant,
}
enum WriteOp {
    Frame(Frame),
    Close,
}
#[derive(Default)]
struct State {
    next: u64,
    front: Option<Front>,
    pending: HashMap<String, Pending>,
    frozen: bool,
    session: Option<String>,
    failed: bool,
    capture: bool,
    codex: bool,
}
impl State {
    fn detach(&mut self) {
        self.front = None;
        self.pending
            .retain(|_, p| matches!(p.origin, Origin::Internal(_)));
    }
    fn emit(&mut self, v: &Value) {
        let Some(front) = self.front.as_mut() else {
            return;
        };
        if v["type"] == "extension_ui_request" {
            if let Some(id) = v["id"].as_str() {
                if front.ui.len() >= MAX_PENDING || id.len() > 1024 {
                    self.detach();
                    return;
                }
                front.ui.insert(id.into());
            }
        }
        if !Packet::new(v, &front.bytes).is_ok_and(|packet| front.output.try_send(packet).is_ok()) {
            self.detach();
        }
    }
    fn fail(&mut self) {
        self.failed = true;
        self.detach();
        self.pending.clear();
    }
    fn dispatch(&mut self, mut v: Value) {
        let response = if self.codex {
            if v.get("method").is_some() {
                if let Some(id) = v["params"]["threadId"].as_str() {
                    if self
                        .session
                        .as_deref()
                        .is_some_and(|expected| expected != id)
                    {
                        self.fail();
                        return;
                    }
                }
                self.emit(&v);
                return;
            }
            if v.get("result").is_some() == v.get("error").is_some() {
                return;
            }
            true
        } else {
            v["type"] == "response"
        };
        let bash = v["type"] == "bash_execution_update";
        if !response && !bash {
            if matches!(
                v["type"].as_str(),
                Some("agent_settled" | "agent_end" | "tool_execution_end")
            ) {
                self.capture = true;
            }
            self.emit(&v);
            return;
        }
        let key = if bash && v.get("commandId").is_some() {
            "commandId"
        } else {
            "id"
        };
        let Some(id) = v[key].as_str().map(str::to_owned) else {
            return;
        };
        let Some(pending) = self.pending.get(&id) else {
            return;
        };
        if (response && !self.codex && v["command"] != pending.command)
            || (bash && pending.command != "bash")
        {
            return;
        }
        if response && pending.command == "get_state" && v["success"] == true {
            let Some(session) = v["data"]["sessionId"].as_str().filter(|s| !s.is_empty()) else {
                self.fail();
                return;
            };
            if self.session.get_or_insert_with(|| session.to_owned()) != session {
                self.fail();
                return;
            }
        }
        match &pending.origin {
            Origin::Internal(tx) => {
                if response {
                    let _ = tx.try_send(Ok(v));
                }
            }
            Origin::Front(connection, original) => {
                if response
                    && v["success"] == true
                    && matches!(pending.command.as_str(), "prompt" | "steer" | "follow_up")
                {
                    self.capture = true;
                }
                if self
                    .front
                    .as_ref()
                    .is_some_and(|f| f.connection == *connection)
                {
                    if let Some(original) = original {
                        v[key] = original.clone();
                    } else if let Some(obj) = v.as_object_mut() {
                        obj.remove(key);
                    }
                    self.emit(&v);
                }
            }
        }
        if response {
            self.pending.remove(&id);
        }
    }
    fn refused(&mut self, id: &str, reason: String) {
        if let Some(p) = self.pending.remove(id) {
            match p.origin {
                Origin::Internal(tx) => {
                    let _ = tx.try_send(Err(reason));
                }
                Origin::Front(..) => self.detach(),
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Pipe {
    state: Arc<Mutex<State>>,
    writes: SyncSender<WriteOp>,
    bytes: Arc<AtomicUsize>,
    prefix: String,
}

impl Pipe {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn start(mut input: ChildStdin, output: ChildStdout, prefix: String, codex: bool) -> Self {
        let (writes, rx) = mpsc::sync_channel(256);
        let this = Self {
            state: Arc::new(Mutex::new(State {
                codex,
                ..State::default()
            })),
            writes,
            bytes: Arc::default(),
            prefix,
        };
        let state = this.state.clone();
        thread::spawn(move || {
            while let Ok(WriteOp::Frame(frame)) = rx.recv() {
                if let Some(id) = &frame.id {
                    if !state.lock().is_ok_and(|s| s.pending.contains_key(id)) {
                        continue;
                    }
                    let admit = if Instant::now() >= frame.expires {
                        Err(FAILED.into())
                    } else if let Some(check) = frame.before {
                        check()
                    } else {
                        Ok(())
                    };
                    // A control caller may have timed out while ownership was
                    // being rechecked. It must not authorize a late write.
                    if !state.lock().is_ok_and(|s| s.pending.contains_key(id)) {
                        continue;
                    }
                    if let Err(reason) = admit {
                        if let Ok(mut s) = state.lock() {
                            s.refused(id, reason)
                        }
                        continue;
                    }
                } else if frame
                    .before
                    .is_some_and(|check| Instant::now() >= frame.expires || check().is_err())
                {
                    continue;
                }
                if input
                    .write_all(&frame.packet.bytes)
                    .and_then(|()| input.flush())
                    .is_err()
                {
                    if let Ok(mut s) = state.lock() {
                        s.fail()
                    }
                    break;
                }
            }
        });
        let state = this.state.clone();
        let reject = this.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            while let Ok(v) = protocol::read(&mut reader, protocol::MAX) {
                if codex && v.get("method").is_some() && v.get("id").is_some() &&
                    reject.notify(json!({"id":v["id"],"error":{"code":-32601,"message":"unattended request refused"}})).is_err(){
                        break
                    }
                if let Ok(mut s) = state.lock() {
                    s.dispatch(v)
                }
            }
            if let Ok(mut s) = state.lock() {
                s.fail()
            }
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
        });
        this
    }

    fn enqueue(&self, mut value: Value, origin: Origin, before: Option<Before>) -> Result<String> {
        let mut s = self.lock();
        let command = value[if s.codex { "method" } else { "type" }]
            .as_str()
            .ok_or(FAILED)?
            .to_owned();
        if s.failed
            || s.pending.len() >= MAX_PENDING
            || command.len() > 128
            || (s.frozen
                && !matches!(
                    command.as_str(),
                    "get_state" | "abort" | "clear_queue" | "thread/read" | "thread/queue/list"
                ))
        {
            return Err(FAILED.into());
        }
        if let Origin::Front(connection, _) = &origin {
            if s.frozen || s.front.as_ref().is_none_or(|f| f.connection != *connection) {
                return Err(FAILED.into());
            }
        }
        s.next += 1;
        let id = format!("{}:{}", self.prefix, s.next);
        let ui = command == "extension_ui_response";
        if !ui {
            value["id"] = json!(id);
        }
        let packet = Packet::new(&value, &self.bytes)?;
        self.writes
            .try_send(WriteOp::Frame(Frame {
                packet,
                id: (!ui).then(|| id.clone()),
                before,
                expires: Instant::now() + TIMEOUT,
            }))
            .map_err(|_| "pi_rpc: queue full")?;
        if !ui {
            s.pending.insert(id.clone(), Pending { command, origin });
        }
        Ok(id)
    }

    pub(crate) fn notify(&self, v: Value) -> Result<()> {
        let packet = Packet::new(&v, &self.bytes)?;
        self.writes
            .try_send(WriteOp::Frame(Frame {
                packet,
                id: None,
                before: None,
                expires: Instant::now() + TIMEOUT,
            }))
            .map_err(|_| FAILED.into())
    }
    pub(crate) fn pin(&self, id: &str) -> Result<()> {
        let mut s = self.lock();
        if s.session.get_or_insert_with(|| id.to_string()) != id {
            return Err(FAILED.into());
        }
        Ok(())
    }
    pub fn call(&self, value: Value, before: Option<Before>) -> Result<Value> {
        let (tx, rx) = mpsc::sync_channel(1);
        let id = self.enqueue(value, Origin::Internal(tx), before)?;
        let result = rx
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|_| Err("pi_rpc: confirmation unavailable".into()));
        self.lock().pending.remove(&id);
        result
    }

    pub fn attach(&self, stream: &UnixStream) -> Result<(u64, SyncSender<()>)> {
        let mut s = self.lock();
        if s.failed || s.frozen {
            return Err(FAILED.into());
        }
        if s.front.is_some() {
            return Err("occupied".into());
        }
        s.next += 1;
        let connection = s.next;
        let (output, rx) = mpsc::sync_channel::<Packet>(1024);
        let mut writer = stream.try_clone().map_err(|_| FAILED)?;
        writer
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|_| FAILED)?;
        s.front = Some(Front {
            connection,
            stream: stream.try_clone().map_err(|_| FAILED)?,
            output,
            bytes: Arc::default(),
            ui: HashSet::new(),
        });
        let (go, gate) = mpsc::sync_channel(1);
        thread::spawn(move || {
            if gate.recv().is_err() {
                return;
            }
            while let Ok(packet) = rx.recv() {
                if writer.write_all(&packet.bytes).is_err() {
                    let _ = writer.shutdown(Shutdown::Both);
                    break;
                }
            }
        });
        Ok((connection, go))
    }
    pub fn take_capture(&self) -> bool {
        std::mem::take(&mut self.lock().capture)
    }
    pub fn attached(&self) -> bool {
        self.lock().front.is_some()
    }
    pub fn detach(&self) {
        self.lock().detach();
    }
    pub fn disconnect(&self, connection: u64) {
        let mut s = self.lock();
        if s.front.as_ref().is_some_and(|f| f.connection == connection) {
            s.detach()
        }
    }
    pub fn frontend(&self, connection: u64, value: Value, before: Before) -> Result<()> {
        let codex = self.lock().codex;
        let command = value[if codex { "method" } else { "type" }]
            .as_str()
            .ok_or(FAILED)?;
        if codex {
            let s = self.lock();
            crate::codex_app_server::check_front(&value, s.session.as_deref().ok_or(FAILED)?)?;
        }
        let original = value.get("id").cloned();
        if original
            .as_ref()
            .is_some_and(|v| v.to_string().len() > 4096)
        {
            return Err(FAILED.into());
        }
        {
            let mut s = self.lock();
            let front = s
                .front
                .as_mut()
                .filter(|f| f.connection == connection)
                .ok_or(FAILED)?;
            if command == "extension_ui_response"
                && !front.ui.remove(value["id"].as_str().ok_or(FAILED)?)
            {
                return Err(FAILED.into());
            }
            if matches!(
                command,
                "new_session"
                    | "switch_session"
                    | "fork"
                    | "clone"
                    | "resume"
                    | "set_session"
                    | "navigate_tree"
                    | "shutdown"
            ) {
                let mut failure = json!({"type":"response","command":command,"success":false,"error":"managed Pi session is pinned"});
                if let Some(id) = original {
                    failure["id"] = id;
                }
                s.emit(&failure);
                return Ok(());
            }
        }
        self.enqueue(value, Origin::Front(connection, original), Some(before))?;
        Ok(())
    }
    pub fn freeze(&self, discard: bool) -> Result<()> {
        let mut s = self.lock();
        if !discard
            && s.pending.values().any(|p| {
                !matches!(
                    p.command.as_str(),
                    "get_state" | "get_messages" | "thread/read" | "thread/queue/list"
                )
            })
        {
            return Err("pi_rpc: pending input".into());
        }
        s.frozen = true;
        s.detach();
        Ok(())
    }
    pub fn frozen(&self) -> bool {
        self.lock().frozen
    }
    pub fn thaw(&self) {
        self.lock().frozen = false;
    }
    pub fn failed(&self) -> bool {
        self.lock().failed
    }
    pub fn close(&self) {
        let mut s = self.lock();
        s.fail();
        let _ = self.writes.try_send(WriteOp::Close);
    }
}
