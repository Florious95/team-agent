use super::{note, ExitCode, Failure, Request, PROTOCOL, VERSION};
use serde_json::{json, Value};
use std::{
    hash::{BuildHasher, RandomState},
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

pub(super) fn nonce() -> String {
    let state = RandomState::new();
    format!("{:016x}{:016x}", state.hash_one(0), state.hash_one(1))
}

pub(super) struct Output {
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) code: ExitCode,
}

impl Output {
    pub(super) fn manual(&mut self, node: &str, as_json: bool) -> Option<super::Scope> {
        if as_json {
            let mut output: Value = serde_json::from_slice(&self.stdout).ok()?;
            let fields = output.as_object_mut()?;
            // No peer can attest to the existence of a reader on this host.
            let claimed = fields.remove("replies").is_some();
            let scope = fields.get("reply_command").and_then(Value::as_str).and_then(super::Scope::manual);
            let checked = scope.as_ref().map(|s| json!(s.command(node)));
            if claimed || fields.get("reply_command") != checked.as_ref() {
                if let Some(command) = checked {
                    fields.insert("reply_command".into(),command);
                } else {
                    fields.remove("reply_command");
                }
                self.stdout = format!("{output}\n").into_bytes();
            }
            scope
        } else {
            let text = std::str::from_utf8(&self.stdout).ok()?;
            let mut scope = None;
            let mut out = String::new();
            for line in text.split_inclusive('\n') {
                if let Some(command) = line.trim_end_matches('\n').strip_prefix("Replies: ") {
                    scope = super::Scope::manual(command);
                    if let Some(s) = &scope {
                        out.push_str(&format!("Replies: {}\n", s.command(node)));
                    }
                } else {
                    out.push_str(line);
                }
            }
            self.stdout = out.into_bytes();
            scope
        }
    }

    pub(super) fn emit(mut self, name: &str, as_json: bool, replies: super::Replies) -> ExitCode {
        let note = note(name);
        if as_json {
            if let Ok(Value::Object(object)) = serde_json::from_slice(&self.stdout) {
                if let Some(i) = self.stdout.iter().position(|b| *b == b'{') {
                    let comma = if object.is_empty() { "" } else { "," };
                    let mut fields = format!("\"node\":{},\"node_note\":{}", json!(name), json!(note));
                    if replies.auto {
                        fields.push_str(",\"replies\":\"auto\"");
                    }
                    if let Some(command) = replies.command {
                        fields.push_str(&format!(",\"reply_command\":{}", json!(command)));
                    }
                    if let Some(message) = replies.note {
                        fields.push_str(&format!(",\"reply_note\":{}", json!(message)));
                    }
                    fields.push_str(comma);
                    self.stdout.splice(i + 1..i + 1, fields.bytes());
                }
            }
        } else {
            if !self.stderr.is_empty() && !self.stderr.ends_with(b"\n") {
                self.stderr.push(b'\n');
            }
            if replies.auto || replies.command.is_some() {
                if !self.stdout.is_empty() && !self.stdout.ends_with(b"\n") {
                    self.stdout.push(b'\n');
                }
                let command = replies.command.as_deref().unwrap_or("arrive in this conversation.");
                let _ = writeln!(self.stdout, "Replies: {command}");
            }
            if let Some(message) = replies.note {
                let _ = writeln!(self.stderr, "{message}");
            }
            let _ = writeln!(self.stderr, "{note}");
        }
        let _ = io::stdout().lock().write_all(&self.stdout);
        let _ = io::stderr().lock().write_all(&self.stderr);
        self.code
    }
}

fn unreachable(target: &str, detail: &str) -> Failure {
    let line = detail.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("SSH connection failed.");
    let clean: String = line.chars().filter(|c| !c.is_control()).collect();
    Failure::new(
        "node_unreachable",
        crate::redaction::redact_external_text(&clean),
        format!("Run ssh {target} once in a terminal and check login and host key trust."),
    )
}

fn incompatible(version: &str) -> Failure {
    Failure::new(
        "node_team_agent_incompatible",
        format!("Incompatible team-agent versions: local {VERSION} (protocol {PROTOCOL}), remote {version}."),
        "Upgrade team-agent on both hosts to compatible versions.",
    )
}

// Separate drains keep either pipe from blocking the other. Only the matching
// end record completes an invocation; inherited SSH descriptors are not EOF.
enum Event {
    Line(Vec<u8>),
    Error(Vec<u8>),
    StdoutClosed,
    StderrClosed,
    Oversize,
}

struct Connection<'a> {
    keep: Option<&'a mut dyn FnMut() -> bool>,
    deadline: Option<Instant>,
    oversized: bool,
    check_at: Instant,
    child: Child,
    events: Receiver<Event>,
    token: String,
    diagnostic: Vec<u8>,
    stderr_closed: bool,
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl<'a> Connection<'a> {
    fn open(target: &str, keep: Option<&'a mut dyn FnMut() -> bool>) -> Result<Self, Failure> {
        let hold = keep.is_some();
        let deadline = hold.then(|| Instant::now() + Duration::from_secs(330));
        let token = nonce();
        let command = format!("exec \"$SHELL\" -lc 'exec team-agent __node-exec {token}'");
        let mut child = Command::new("ssh")
            .args([
                "-T",
                "-a",
                "-x",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "ClearAllForwardings=yes",
            ])
            .args(
                ["-o", "ControlMaster=no", "-o", "PermitLocalCommand=no", "-o", "Tunnel=no"]
                    .into_iter()
                    .filter(|_| hold),
            )
            .args(["--", target, &command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if hold { Stdio::null() } else { Stdio::piped() })
            .spawn()
            .map_err(|e| unreachable(target, &e.to_string()))?;
        let stdout = child.stdout.take().ok_or_else(|| unreachable(target, "Missing SSH output."))?;
        let stderr = child.stderr.take();
        let (tx, events) = mpsc::sync_channel(32);
        let err = tx.clone();
        thread::spawn(move || {
            // Bound the stream before line splitting, including a missing LF
            // and any login banner. Ordinary commands have no page budget.
            let limit = if hold { 16 * 1024 * 1024 + 1 } else { u64::MAX };
            let mut reader = BufReader::new(stdout).take(limit);
            loop {
                let mut line = Vec::new();
                if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n != 0) {
                    break;
                }
                if hold && reader.limit() == 0 {
                    let _ = tx.send(Event::Oversize);
                    return;
                }
                if tx.send(Event::Line(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Event::StdoutClosed);
        });
        thread::spawn(move || {
            let Some(mut stderr) = stderr else { return };
            let mut buf = [0; 8192];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 || err.send(Event::Error(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            let _ = err.send(Event::StderrClosed);
        });
        Ok(Self {
            child,
            events,
            token,
            diagnostic: Vec::new(),
            stderr_closed: hold,
            keep,
            deadline,
            oversized: false,
            check_at: Instant::now() + Duration::from_millis(500),
        })
    }

    fn receive(&mut self, until: Option<Instant>) -> Option<Event> {
        let deadline = until.or(self.deadline);
        loop {
            let Some(deadline) = deadline else { return self.events.recv().ok() };
            // Streaming output must not postpone the ownership check either.
            let now = Instant::now();
            let left = deadline.checked_duration_since(now)?;
            let interval = if let Some(keep) = &mut self.keep {
                if now >= self.check_at {
                    if !keep() {
                        return None;
                    }
                    self.check_at = now + Duration::from_millis(500);
                }
                left.min(self.check_at.saturating_duration_since(Instant::now()))
            } else {
                left
            };
            match self.events.recv_timeout(interval) {
                Ok(Event::Oversize) => {
                    self.oversized = true;
                    return None;
                }
                Ok(event) => return Some(event),
                Err(RecvTimeoutError::Timeout) if self.keep.is_some() => (),
                Err(_) => return None,
            }
        }
    }

    fn drain_errors(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(40);
        while !self.stderr_closed && Instant::now() < deadline {
            match self.events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Event::Error(bytes)) => self.diagnostic.extend(bytes),
                Ok(Event::StderrClosed) | Err(_) => break,
                _ => (),
            }
        }
    }

    fn ready(&mut self, target: &str) -> Result<String, Failure> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let prefix = format!("team-agent-node ready {} ", self.token);
        while let Some(event) = self.receive(Some(deadline)) {
            match event {
                Event::Line(line) => {
                    let Some(rest) = line.strip_prefix(prefix.as_bytes()).and_then(|s| s.strip_suffix(b"\n"))
                    else {
                        continue;
                    };
                    let info = String::from_utf8_lossy(rest);
                    let Some((protocol, version)) = info.split_once(' ') else {
                        continue;
                    };
                    if protocol != PROTOCOL {
                        return Err(incompatible(&info));
                    }
                    self.diagnostic.clear();
                    return Ok(version.to_owned());
                }
                Event::Error(bytes) => self.diagnostic.extend(bytes),
                Event::StderrClosed => self.stderr_closed = true,
                Event::StdoutClosed => {
                    self.drain_errors();
                    // A process can close stdout just before its exit status is ready.
                    let until = deadline.min(Instant::now() + Duration::from_millis(100));
                    loop {
                        match self.child.try_wait() {
                            Ok(Some(status)) => match status.code() {
                                Some(127) => {
                                    return Err(Failure::new(
                                        "node_team_agent_missing",
                                        "Remote team-agent was not found.",
                                        "Install team-agent on the remote login PATH.",
                                    ))
                                }
                                Some(255) | None => break,
                                Some(_) => return Err(incompatible("unknown")),
                            },
                            Ok(None) if Instant::now() < until => {
                                thread::park_timeout(Duration::from_millis(2))
                            }
                            _ => break,
                        }
                    }
                    break;
                }
                Event::Oversize => break,
            }
        }
        let detail = String::from_utf8_lossy(&self.diagnostic).replace(&self.token, "[redacted]");
        Err(unreachable(target, &detail))
    }

    fn read_output(&mut self, request: &Request, scope: &mut Option<Value>) -> Result<Output, Failure> {
        let prefix = format!("team-agent-node end {} ", self.token);
        let scope_prefix = format!("team-agent-node scope {} ", self.token);
        let mut stdout = Vec::new();
        let mut expect_scope = request.reply.as_ref().is_some_and(|r| !r.hold);
        while let Some(event) = self.receive(None) {
            match event {
                Event::Error(bytes) => self.diagnostic.extend(bytes),
                Event::StderrClosed => self.stderr_closed = true,
                Event::StdoutClosed | Event::Oversize => break,
                Event::Line(line) => {
                    if std::mem::take(&mut expect_scope) {
                        if let Some(record) = line.strip_prefix(scope_prefix.as_bytes()) {
                            *scope = serde_json::from_slice(record).ok();
                            continue;
                        }
                    }
                    let code = match line.strip_prefix(prefix.as_bytes()) {
                        Some(b"0\n") => ExitCode::Ok,
                        Some(b"1\n") => ExitCode::Error,
                        Some(b"2\n") => ExitCode::Usage,
                        _ => {
                            stdout.extend(line);
                            continue;
                        }
                    };
                    if stdout.ends_with(b"\n") {
                        stdout.pop();
                    }
                    self.drain_errors();
                    return Ok(Output { stdout, stderr: std::mem::take(&mut self.diagnostic), code });
                }
            }
        }
        Err(Failure::unknown(request))
    }
}

pub(super) fn verify(target: &str) -> Result<String, Failure> {
    Connection::open(target, None)?.ready(target)
}

pub(super) fn execute(
    target: &str,
    request: &Request,
    content: &str,
    scope: &mut Option<Value>,
) -> Result<Output, Failure> {
    let mut conn = Connection::open(target, None)?;
    conn.ready(target)?;
    let mut input = conn.child.stdin.take().ok_or_else(|| Failure::unknown(request))?;
    writeln!(input, "{}", json!(request))
        .and_then(|()| input.write_all(content.as_bytes()))
        .map_err(|_| Failure::unknown(request))?;
    drop(input);
    conn.read_output(request, scope)
}

pub(super) enum ReadError {
    Disconnected,
    Oversize,
}

pub(super) fn fetch(
    target: &str,
    request: &Request,
    keep: &mut dyn FnMut() -> bool,
) -> Result<Output, ReadError> {
    let mut conn = Connection::open(target, Some(keep)).map_err(|_| ReadError::Disconnected)?;
    let result = (|| {
        conn.ready(target).ok()?;
        // The pipe stays owned by the child handle throughout the long read.
        writeln!(conn.child.stdin.as_mut()?, "{}", json!(request)).ok()?;
        conn.read_output(request, &mut None).ok()
    })();
    result.ok_or(if conn.oversized { ReadError::Oversize } else { ReadError::Disconnected })
}
