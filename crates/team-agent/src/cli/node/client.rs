use super::{note, ExitCode, Failure, Request, PROTOCOL, VERSION};
use serde_json::{json, Value};
use std::{
    hash::{BuildHasher, RandomState},
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

pub(super) fn nonce() -> String {
    let state = RandomState::new();
    format!("{:016x}{:016x}", state.hash_one(0), state.hash_one(1))
}

pub(super) struct Output {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    code: ExitCode,
}

impl Output {
    pub(super) fn emit(mut self, name: &str, as_json: bool) -> ExitCode {
        let note = note(name);
        if as_json {
            if let Ok(Value::Object(object)) = serde_json::from_slice(&self.stdout) {
                if let Some(i) = self.stdout.iter().position(|b| *b == b'{') {
                    let comma = if object.is_empty() { "" } else { "," };
                    let fields = format!("\"node\":{},\"node_note\":{}{comma}", json!(name), json!(note));
                    self.stdout.splice(i + 1..i + 1, fields.bytes());
                }
            }
        } else {
            if !self.stderr.is_empty() && !self.stderr.ends_with(b"\n") {
                self.stderr.push(b'\n');
            }
            let _ = writeln!(self.stderr, "{note}");
        }
        let _ = io::stdout().lock().write_all(&self.stdout);
        let _ = io::stderr().lock().write_all(&self.stderr);
        self.code
    }
}

fn unreachable(target: &str, detail: &str) -> Failure {
    let line = detail
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("SSH connection failed.");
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
        format!(
            "Incompatible team-agent versions: local {VERSION} (protocol {PROTOCOL}), remote {version}."
        ),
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
}

struct Connection {
    child: Child,
    events: Receiver<Event>,
    token: String,
    diagnostic: Vec<u8>,
    stderr_closed: bool,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Connection {
    fn open(target: &str) -> Result<Self, Failure> {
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
                "--",
                target,
                &command,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| unreachable(target, &e.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| unreachable(target, "Missing SSH output."))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| unreachable(target, "Missing SSH diagnostics."))?;
        let (tx, events) = mpsc::channel();
        let err = tx.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                if !matches!(reader.read_until(b'\n', &mut line), Ok(n) if n != 0) {
                    break;
                }
                if tx.send(Event::Line(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Event::StdoutClosed);
        });
        thread::spawn(move || {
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
            stderr_closed: false,
        })
    }

    fn drain_errors(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(40);
        while !self.stderr_closed && Instant::now() < deadline {
            match self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Event::Error(bytes)) => self.diagnostic.extend(bytes),
                Ok(Event::StderrClosed) | Err(_) => break,
                _ => (),
            }
        }
    }

    fn ready(&mut self, target: &str) -> Result<String, Failure> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let prefix = format!("team-agent-node ready {} ", self.token);
        while Instant::now() < deadline {
            match self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Event::Line(line)) => {
                    let Some(rest) = line
                        .strip_prefix(prefix.as_bytes())
                        .and_then(|s| s.strip_suffix(b"\n"))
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
                Ok(Event::Error(bytes)) => self.diagnostic.extend(bytes),
                Ok(Event::StderrClosed) => self.stderr_closed = true,
                Ok(Event::StdoutClosed) => {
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
                Err(_) => break,
            }
        }
        let detail = String::from_utf8_lossy(&self.diagnostic).replace(&self.token, "[redacted]");
        Err(unreachable(target, &detail))
    }

    fn read_output(&mut self, request: &Request) -> Result<Output, Failure> {
        let prefix = format!("team-agent-node end {} ", self.token);
        let mut stdout = Vec::new();
        while let Ok(event) = self.events.recv() {
            match event {
                Event::Error(bytes) => self.diagnostic.extend(bytes),
                Event::StderrClosed => self.stderr_closed = true,
                Event::StdoutClosed => break,
                Event::Line(line) => {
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
                    return Ok(Output {
                        stdout,
                        stderr: std::mem::take(&mut self.diagnostic),
                        code,
                    });
                }
            }
        }
        Err(Failure::unknown(request))
    }
}

pub(super) fn verify(target: &str) -> Result<String, Failure> {
    Connection::open(target)?.ready(target)
}

pub(super) fn execute(target: &str, request: &Request, content: &str) -> Result<Output, Failure> {
    let mut conn = Connection::open(target)?;
    conn.ready(target)?;
    let mut input = conn.child.stdin.take().ok_or_else(|| Failure::unknown(request))?;
    writeln!(input, "{}", json!(request))
        .and_then(|()| input.write_all(content.as_bytes()))
        .map_err(|_| Failure::unknown(request))?;
    drop(input);
    conn.read_output(request)
}
