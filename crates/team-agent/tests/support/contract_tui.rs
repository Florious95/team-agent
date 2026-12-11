//! A contract seat on a real tmux server, for tests that drive the runtime against a live pane.
//!
//! A private tmux server holds the workspace's team session, with one window for the seat. The
//! seat's pane runs a stand-in Codex TUI (the test binary, re-executed as its ignored
//! `fake_codex_tui` helper, whose body is [`fake_codex_tui_main`]). It draws an inline Codex
//! composer, accepts a bracketed paste into that composer, moves the composer into its history on
//! Enter, answers `/status` with a status card naming its session, and exits on `/exit`. A `codex`
//! wrapper on PATH answers the version and model catalog and otherwise execs that same image, so a
//! launch by the runtime also runs it; `codex resume … <id>` reports `<id>`, a fresh launch reports
//! a new session. The native store holds the committed startup exactly as a live launch leaves it:
//! status `Starting`, no bound session, `session observation deferred`. The framework row records
//! the seat's history or none. No real provider runs.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use team_agent::contract_runtime::backend::{root_for, scope_for, Binding};
use team_agent_contract::contract::delivery::DeliveryEffect;
use team_agent_contract::contract::session::CwdIdentity;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::{
    digest, digest_hex,
    files::ScopedDirectory,
    process::{capture_process, fingerprint_file, resolve_cwd},
    transport::TargetReceipt,
};
use team_agent_contract::orchestration::store::*;

pub const TEAM: &str = "deferred";
pub const SEAT: &str = "worker";
pub const SESSION: &str = "team-deferred";
pub const GENERATION: &str = "deferred-generation-1";
pub const VERSION: &str = "0.174.0";
/// The native session the seat really holds; its startup observation never bound it.
pub const OWN: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
/// The session a fresh launch of the stand-in creates.
pub const FRESH: &str = "f0e1d2c3-b4a5-4968-8776-655443322110";
pub const FIRST_SEND_AT: &str = "2026-12-01T10:00:00Z";
pub const READY: &str = "› Ask Codex to do anything";

// ---------------------------------------------------------------------------------------------
// The stand-in Codex TUI.

/// The body of each test binary's ignored `fake_codex_tui` helper: the pane process of the lab.
/// Without the lab's operands it returns at once.
pub fn fake_codex_tui_main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(split) = args.iter().position(|arg| arg == "--") else { return };
    let Some(state) = args.get(split + 1).map(PathBuf::from) else { return };
    if !state.join("lab").is_file() {
        return;
    }
    codex_tui(&state, &args[split + 2..]);
}

fn append(path: &Path, bytes: &[u8]) {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn codex_tui(state: &Path, args: &[String]) -> ! {
    let _ = std::process::Command::new("stty").args(["raw", "-echo"]).status();
    // A served lab: like a provider, the seat process itself starts its Team tool server (once).
    let serve = state.join("serve.run");
    if std::fs::rename(state.join("serve"), &serve).is_ok() {
        let _ = std::process::Command::new("/bin/sh")
            .arg(&serve)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    // A busy stand-in ignores Enter, like a turn in progress; Ctrl-G ends the turn.
    let mut busy = args.first().is_some_and(|arg| arg == "busy");
    let session = match args.first().map(String::as_str) {
        Some("resume") => args.last().cloned().unwrap_or_default(),
        Some("own") | Some("busy") => OWN.to_owned(),
        _ => FRESH.to_owned(),
    };
    let pid = std::process::id();
    append(&state.join("launches.log"), format!("pid={pid} session={session} args={args:?}\n").as_bytes());
    let cwd = std::env::current_dir().unwrap();
    let session_footer = args.windows(2).any(|pair|
        pair[0] == "-c" && pair[1] == r#"tui.status_line=["session-id"]"#);
    let mut history: Vec<String> = Vec::new();
    let mut input = String::new();
    // Like Codex, ask the terminal for bracketed paste: a pasted newline stays in the composer.
    // Like Codex 0.174, the composer sits between two full-width rules, with a status line below
    // the closing rule; the shortcut hint shows only while the composer is empty. An
    // `older-layout` file in the state directory switches to the earlier layout: no rules, and a
    // hint row one blank row below the composer.
    let render = |history: &[String], input: &str, busy: bool| {
        let older = state.join("older-layout").exists();
        let rule = "─".repeat(120);
        let mut out = String::from("\x1b[?2004h\x1b[2J\x1b[H");
        let skip = history.len().saturating_sub(30);
        for line in &history[skip..] {
            out.push_str(line);
            out.push_str("\r\n");
        }
        if busy {
            out.push_str(if older { "• Working (3s • esc to interrupt)\r\n" } else { "• Working (3s • esc to interrupt)\r\n\r\n" });
        }
        if !older {
            out.push_str(&rule);
            out.push_str("\r\n");
        }
        if input.is_empty() {
            out.push_str(READY)
        } else {
            for (index, line) in input.split('\n').enumerate() {
                out.push_str(if index == 0 { "› " } else { "\r\n  " });
                out.push_str(line);
            }
        }
        if older {
            out.push_str("\r\n\r\n  ? for shortcuts                                        100% context left");
        } else {
            out.push_str("\r\n");
            out.push_str(&rule);
            if session_footer {
                out.push_str(&format!("\r\n  {session}"));
            } else {
                out.push_str("\r\n  first-model default · work");
            }
            if input.is_empty() {
                out.push_str("\r\n  ← for agents · ? for shortcuts");
            }
        }
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(out.as_bytes()).unwrap();
        stdout.flush().unwrap();
    };
    render(&history, &input, busy);
    let mut stdin = std::io::stdin().lock();
    let mut buffer = [0u8; 512];
    let (start, end) = ("\x1b[200~", "\x1b[201~");
    let (mut pasting, mut pending) = (false, String::new());
    loop {
        let read = match stdin.read(&mut buffer) {
            Ok(0) | Err(_) => std::process::exit(0),
            Ok(read) => read,
        };
        append(&state.join(format!("input-{pid}.log")), &buffer[..read]);
        let text = std::mem::take(&mut pending) + &String::from_utf8_lossy(&buffer[..read]);
        let mut rest = text.as_str();
        while let Some(ch) = rest.chars().next() {
            if let Some(after) = rest.strip_prefix(start) {
                (pasting, rest) = (true, after);
                continue;
            }
            if let Some(after) = rest.strip_prefix(end) {
                (pasting, rest) = (false, after);
                continue;
            }
            if ch == '\x1b' && (start.starts_with(rest) || end.starts_with(rest)) {
                pending = rest.to_owned();
                break;
            }
            rest = &rest[ch.len_utf8()..];
            match ch {
                '\r' | '\n' if pasting => input.push('\n'),
                '\r' | '\n' if !busy => {
                    match input.as_str() {
                        "" => {}
                        "/exit" => std::process::exit(0),
                        "/status" if state.join("tabbed-status").exists() => {
                            print!("\x1b[2J\x1b[H>_ Session status   v0.174.0\r\nOverview  Configuration  Session\r\n↔  ↑/↓/j/k  c all  u usage  esc");
                            std::io::stdout().flush().unwrap();
                            let mut key = [0];
                            while key != [27] {
                                if stdin.read_exact(&mut key).is_err() { std::process::exit(0); }
                            }
                        }
                        "/status" => history.extend([
                            "› /status".to_owned(),
                            String::new(),
                            format!(">_ OpenAI Codex (v{VERSION})"),
                            String::new(),
                            "  Model: first-model".to_owned(),
                            format!("  Directory: {}", cwd.display()),
                            format!("  Session: {session}"),
                            String::new(),
                        ]),
                        other => history.extend(other.split('\n').enumerate()
                            .map(|(index, line)| format!("{}{line}", if index == 0 { "› " } else { "  " }))),
                    }
                    input.clear();
                }
                '\u{7}' => busy = false,
                '\u{7f}' | '\u{8}' => {
                    input.pop();
                }
                ch if !ch.is_control() => input.push(ch),
                _ => {}
            }
        }
        render(&history, &input, busy);
    }
}

// ---------------------------------------------------------------------------------------------
// The lab.

pub struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
impl RestoreEnv {
    pub fn capture() -> Self {
        Self(["TMPDIR", "HOME", "PATH"].into_iter().map(|key| (key, std::env::var_os(key))).collect())
    }
}
impl Drop for RestoreEnv {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// A private tmux server; killed with the lab, which ends every pane process it holds.
pub struct TmuxServer {
    pub tmux: PathBuf,
    pub socket: PathBuf,
    pub config: PathBuf,
}
impl TmuxServer {
    pub fn run(&self, args: &[&str]) -> std::process::Output {
        std::process::Command::new(&self.tmux)
            .arg("-f")
            .arg(&self.config)
            .arg("-S")
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap()
    }
    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }
    pub fn capture(&self, pane: &str) -> String {
        String::from_utf8_lossy(&self.run(&["capture-pane", "-p", "-t", pane]).stdout).into_owned()
    }
    pub fn panes(&self) -> String {
        String::from_utf8_lossy(&self.run(&["list-panes", "-a", "-F", "#{window_name} #{pane_id} #{pane_pid} #{pane_dead}"]).stdout)
            .into_owned()
    }
}
impl Drop for TmuxServer {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
    }
}

pub fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Composer {
    Ready,
    Busy,
}

/// Seat history as the restart contract defines it for every seat kind.
#[derive(Clone, Copy, PartialEq)]
pub enum History {
    /// A business message was delivered and a result reported.
    Worked,
    /// The seat never did any work.
    None,
}

pub struct Lab {
    pub root: PathBuf,
    pub cwd: CwdIdentity,
    pub binding: Binding,
    pub state: PathBuf,
    pub pane: String,
    pub pid: u32,
    pub process: team_agent_contract::host::process::ProcessStamp,
    // Field order is drop order: the server (and its panes) go before the environment and lock.
    pub server: TmuxServer,
    /// A served lab's live tool-server connection (request writer, response reader).
    pub mcp: Option<(std::fs::File, std::io::BufReader<std::fs::File>)>,
    _env: RestoreEnv,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.server.run(&["kill-server"]);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Lab {
    pub fn new(label: &str, composer: Composer, history: History) -> Self {
        Self::build(label, composer, history, false)
    }

    /// The same lab, except that the seat's pane process starts the shipped `team-agent
    /// contract-mcp` as its own child, exactly as a provider starts its Team tool server, and the
    /// lab completes `initialize` and `tools/list` on that connection. The seat's record carries
    /// the provider's per-generation server key; its native session stays unbound.
    pub fn served(label: &str, composer: Composer, history: History) -> Self {
        Self::build(label, composer, history, true)
    }

    fn build(label: &str, composer: Composer, history: History, served: bool) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // PATH, HOME and TMPDIR are process-wide: one lab at a time.
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let one_at_a_time = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let env = RestoreEnv::capture();
        std::env::set_var("TMPDIR", "/tmp");
        let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = Path::new("/tmp").canonicalize().unwrap();
        let root = tmp.join(format!("ta-ccf-{label}-{}-{serial}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let (wrappers, engines, home, state) = (root.join("wrappers"), root.join("engines"), root.join("home"), root.join("fake"));
        for path in [&wrappers, &engines, &home, &state] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(state.join("lab"), b"").unwrap();

        // The stand-in's image is a copy of this test binary; `codex` on PATH is a wrapper that
        // answers discovery and otherwise execs that image as the `fake_codex_tui` helper.
        let engine = engines.join("codex");
        std::fs::copy(std::env::current_exe().unwrap(), &engine).unwrap();
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
        let engine_sha = fingerprint_file(&engine, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap();
        let helper = format!(
            "'{}' --exact fake_codex_tui --ignored --nocapture --test-threads=1 -- '{}'",
            engine.display(),
            state.display()
        );
        write_executable(
            &wrappers.join("codex"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n --version) echo 'codex-cli {VERSION}'; exit 0;;\n debug) echo '{{\"models\":[{{\"slug\":\"first-model\",\"visibility\":\"list\",\"supported_reasoning_levels\":[]}}]}}'; exit 0;;\nesac\nexec {helper} \"$@\"\n"
            ),
        );
        std::env::set_var(
            "PATH",
            format!("{}:{}:{}", wrappers.display(), engines.display(), std::env::var("PATH").unwrap_or_default()),
        );
        std::env::set_var("HOME", &home);

        let cwd = resolve_cwd(&root).unwrap();
        let scope = scope_for(&cwd, TEAM).unwrap();
        let durable = root_for(&cwd.path, &scope);
        std::fs::create_dir_all(&durable).unwrap();
        let candidate = std::env::current_exe().unwrap().canonicalize().unwrap();
        // The PATH entry as found, exactly as the runtime records its own tmux client.
        let tmux = team_agent::contract_runtime::discovery::public_command("tmux").expect("tmux is required on PATH").entry;
        let binding = Binding {
            version: 1,
            workspace: cwd.clone(),
            team: TEAM.into(),
            scope: scope.clone(),
            endpoint: format!("framework:{}", scope.as_str()),
            candidate_sha256: fingerprint_file(&candidate, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap(),
            candidate,
            tmux: tmux.clone(),
            transport_root: root.join("native-store"),
        };
        drop(ProjectionStore::create(&binding.transport_root, scope.clone(), &binding.endpoint).unwrap());
        std::fs::write(durable.join("framework-binding.json"), serde_json::to_vec(&binding).unwrap()).unwrap();

        let team_dir = root.join(".team").join(TEAM);
        std::fs::create_dir_all(team_dir.join("agents")).unwrap();
        std::fs::write(team_dir.join("TEAM.md"), format!("---\nname: {TEAM}\n---\nFixture team.\n")).unwrap();
        std::fs::write(
            team_dir.join("agents").join(format!("{SEAT}.md")),
            "---\nname: worker\nprovider: codex\nmodel: first-model\n---\nWorker.\n",
        )
        .unwrap();

        // The workspace's team session, configured as the runtime configures its own servers.
        let sockets = root.join("x");
        std::fs::DirBuilder::new().mode(0o700).create(&sockets).unwrap();
        let config = root.join("tmux.conf");
        std::fs::write(
            &config,
            "set-option -g default-shell /bin/sh\nset-window-option -g remain-on-exit on\nset-option -s exit-empty on\n",
        )
        .unwrap();
        let server = TmuxServer { tmux, socket: sockets.join("s"), config };
        if served {
            for fifo in ["mcp-in", "mcp-out"] {
                let made = std::process::Command::new("mkfifo").arg(state.join(fifo)).status().unwrap();
                assert!(made.success(), "mkfifo {fifo}");
            }
            let quote = |path: &Path| format!("'{}'", path.display());
            std::fs::write(
                state.join("serve"),
                format!(
                    "while [ ! -f {go} ]; do sleep 0.05; done\n: > {serving}\nexec {bin} contract-mcp --workspace {root} --team {TEAM} --seat {SEAT} --instance instance-first --generation 1 < {input} > {output} 2> {error}\n",
                    go = quote(&state.join("go")),
                    serving = quote(&state.join("serving")),
                    bin = quote(Path::new(env!("CARGO_BIN_EXE_team-agent"))),
                    root = quote(&root),
                    input = quote(&state.join("mcp-in")),
                    output = quote(&state.join("mcp-out")),
                    error = quote(&state.join("mcp-err")),
                ),
            )
            .unwrap();
        }
        let mode = if composer == Composer::Busy { "busy" } else { "own" };
        let footer = if composer == Composer::Ready { r#" -c 'tui.status_line=["session-id"]'"# } else { "" };
        let command = format!("exec {helper} {mode}{footer}");
        let created = server.ok(&[
            "new-session", "-d", "-s", SESSION, "-n", SEAT, "-x", "120", "-y", "40", "-c",
            root.to_str().unwrap(), "-P", "-F", "#{session_id}\t#{window_id}\t#{pane_id}\t#{pane_pid}", &command,
        ]);
        let fields: Vec<String> = created.trim_end().split('\t').map(str::to_owned).collect();
        let (session_id, window_id, pane, pid) = (fields[0].clone(), fields[1].clone(), fields[2].clone(), fields[3].parse::<u32>().unwrap());
        // A second window keeps the team session while the seat's window is replaced.
        server.ok(&["new-window", "-d", "-t", SESSION, "-n", "peer", "/bin/sleep", "600"]);
        wait_for("the stand-in's composer", || server.capture(&pane).contains("› "));
        let mut process = None;
        wait_for("the seat's carrier image", || {
            process = capture_process(pid, &engine, engine_sha, Duration::from_secs(2)).ok();
            process.is_some()
        });
        let process = process.unwrap();
        for (option, value) in [
            ("@team_agent_owner_workspace", cwd.path.to_str().unwrap()),
            ("@team_agent_owner_team", TEAM),
            ("@team_agent_owner_generation", GENERATION),
        ] {
            server.ok(&["set-option", "-t", SESSION, option, value]);
        }

        // The committed native startup, as a live launch leaves it.
        let identity = InstanceIdentity {
            scope: scope.clone(),
            seat: SeatId::new(SEAT).unwrap(),
            instance: InstanceId::new("instance-first").unwrap(),
            generation: Generation(1),
        };
        let directory = ScopedDirectory::create(&root.join("native"), identity.clone()).unwrap();
        let owner = directory.receipt();
        let socket = std::fs::symlink_metadata(&server.socket).unwrap();
        let signature = digest_hex(digest(
            format!(
                "{}:{}:{}:{}:{}:{}",
                owner.owner.scope.as_str(),
                owner.owner.seat.as_str(),
                owner.owner.instance.as_str(),
                owner.owner.generation.0,
                owner.device,
                owner.inode
            )
            .as_bytes(),
        ));
        let binding_key = digest_hex(digest(
            format!("shared-v1:{signature}:{}:{}:false:{}", socket.dev(), socket.ino(), server.socket.display()).as_bytes(),
        ));
        server.ok(&["set-option", "-p", "-t", &pane, "@tac_binding", &binding_key]);
        let provider = ProviderId::new("codex_tui").unwrap();
        let native = NativeIdentity {
            version: VERSION.into(),
            harness: "codex".into(),
            ui: "tui".into(),
            platform: if cfg!(target_os = "macos") { Platform::MacOs } else { Platform::Linux },
            executable_sha256: engine_sha,
        };
        let seat = SeatRecord {
            identity: identity.clone(),
            provider: provider.clone(),
            native: native.clone(),
            cwd: cwd.clone(),
            endpoint: server.socket.to_string_lossy().into_owned(),
            pane: pane.clone(),
            binding_key: binding_key.clone(),
            profile: "codex-tui-v1".into(),
            server_key: if served { team_agent_contract::providers::codex::server_key(&identity) } else { "fixture".into() },
            evidence_kind: EvidenceKind::Native,
            // A live contract start commits its seat as Starting and leaves it there.
            status: SeatStatus::Starting,
            process: Some(process.identity.clone()),
            physical: Some(TargetReceipt {
                directory: owner.clone(),
                endpoint: server.socket.clone(),
                socket_device: socket.dev(),
                socket_inode: socket.ino(),
                shared_endpoint: true,
                created_session: false,
                session: session_id,
                window: window_id,
                pane: pane.clone(),
                columns: 120,
                rows: 40,
                binding: binding_key,
                process: process.clone(),
                provider,
                cwd: cwd.clone(),
                native,
                evidence_kind: EvidenceKind::Native,
                candidate_sha256: binding.candidate_sha256,
                native_session: None,
            }),
            // The startup observation was deferred, so no native session is bound.
            session: None,
            resources: vec![],
            workspace_resources: vec![],
            bootstrap_used: true,
        };
        let operation = OperationRecord {
            id: OperationId::new("controlled-start").unwrap(),
            kind: TransactionKind::Startup,
            target: seat.clone(),
            parent: None,
            phase: Phase::F5Receipt,
            pending: None,
            spawn_observation: None,
            native_launch: None,
            resources: vec![],
            effect: DeliveryEffect::NoEffect,
            outcome: Outcome::Committed,
            preserved: vec![],
            failure: Some("session observation deferred: native control SessionInspect: disposition=Unresolved".into()),
            recovery_failure: None,
            stop_receipt: None,
        };
        let mut store = ProjectionStore::open(&binding.transport_root, scope.clone(), &binding.endpoint).unwrap();
        store.fixture_put_seat(&seat).unwrap();
        store.fixture_put_operation(&operation).unwrap();
        drop(store);

        // The framework row, with the seat's history when it has worked (a delivered business
        // message and a result).
        let mut row = json!({
            "agent_id": SEAT, "provider": "codex_tui", "contract_provider": "codex_tui", "runtime_family": "contract",
            "status": "running", "contract_scope": scope.as_str(), "contract_instance": "instance-first",
            "generation": 1, "native_endpoint": server.socket, "native_pane": pane, "pane_id": pane,
            "tmux_endpoint": server.socket, "model": "first-model", "owner_team_id": TEAM, "team_key": TEAM,
            "session_id": null,
        });
        if history == History::Worked {
            row["first_send_at"] = json!(FIRST_SEND_AT);
            row["last_result_at"] = json!(FIRST_SEND_AT);
            row["task_prompt_delivered"] = json!(true);
        }
        let team = json!({"team_key": TEAM, "active_team_key": TEAM, "team_dir": team_dir, "workspace": root,
            "status": "alive", "session_name": SESSION, "generation": GENERATION, "tmux_endpoint": server.socket,
            "agents": {SEAT: row}});
        let mut file = team.clone();
        file["teams"] = json!({ TEAM: team });
        let runtime = root.join(".team").join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("state.json"), serde_json::to_vec_pretty(&file).unwrap()).unwrap();

        let mcp = served.then(|| {
            std::fs::write(state.join("go"), b"").unwrap();
            wait_for("the seat's tool server", || state.join("serving").exists());
            let writer = std::fs::OpenOptions::new().write(true).open(state.join("mcp-in")).unwrap();
            let reader = std::io::BufReader::new(std::fs::File::open(state.join("mcp-out")).unwrap());
            let mut mcp = (writer, reader);
            for (id, method, params) in [
                (1, "initialize", json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "lab", "version": "1"}})),
                (2, "tools/list", json!({})),
                // Facts are recorded after each flushed response; one more answer settles them.
                (3, "tools/list", json!({})),
            ] {
                let response = mcp_request(&mut mcp, id, method, params);
                assert!(
                    response.get("result").is_some(),
                    "served lab {method}: {response} server stderr: {}",
                    std::fs::read_to_string(state.join("mcp-err")).unwrap_or_default()
                );
            }
            mcp
        });

        Self { root, cwd, binding, state, pane, pid, process, server, mcp, _env: env, _serial: one_at_a_time }
    }

    /// The handler `team restart --session preserve` reaches (no fresh permission).
    pub fn restart(&self) -> Value {
        match team_agent::cli::lifecycle_port::restart(&self.cwd.path, false, Some(TEAM), None) {
            Ok(value) => value,
            Err(error) => json!({"restart_handler_error": format!("{error:?}")}),
        }
    }

    /// The seat's current native record.
    pub fn seat(&self) -> Option<SeatRecord> {
        ProjectionStore::open(&self.binding.transport_root, self.binding.scope.clone(), &self.binding.endpoint)
            .unwrap()
            .seat(&SeatId::new(SEAT).unwrap())
            .unwrap()
    }

    /// Every byte any stand-in pane received.
    pub fn inputs(&self) -> String {
        let mut all = String::new();
        for entry in std::fs::read_dir(&self.state).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("input-") {
                all.push_str(&String::from_utf8_lossy(&std::fs::read(entry.path()).unwrap()));
            }
        }
        all
    }

    /// `team-agent send <seat> <text>` from the operator: one framed business message.
    pub fn send(&self, text: &str, mailbox: bool) -> Value {
        let presentation = team_agent::messaging::presentation::PresentationRequest::default();
        team_agent::station::send::execute(
            team_agent::station::send::Request {
                workspace: &self.cwd.path, team: Some(TEAM), to: SEAT, content: text, task_id: None,
                message_id: None, presentation: &presentation, mailbox, envelope: None,
            },
            team_agent::station::send::Authority::Operator { sender: "operator" },
        )
        .unwrap_or_else(|error| json!({"send_error": error}))
    }

    /// The seat's `report_result`: a result envelope from the seat to its leader.
    pub fn report(&self, summary: &str) -> Value {
        let presentation = team_agent::messaging::presentation::PresentationRequest::default();
        let envelope = json!({
            "agent_id": SEAT, "task_id": "task-1", "status": "done", "summary": summary,
            "schema_version": "result_envelope_v1", "presentation": presentation,
        });
        team_agent::station::send::execute(
            team_agent::station::send::Request {
                workspace: &self.cwd.path, team: Some(TEAM), to: "leader", content: summary,
                task_id: Some("task-1"), message_id: None, presentation: &presentation, mailbox: false,
                envelope: Some(&envelope),
            },
            team_agent::station::send::Authority::Seat { sender: SEAT, team: TEAM },
        )
        .unwrap_or_else(|error| json!({"send_error": error}))
    }

    /// Every copy of the seat's framework row in the runtime state: the active team's top-level
    /// mirror and the team's own entry.
    pub fn rows(&self) -> Vec<(&'static str, Value)> {
        let path = self.root.join(".team").join("runtime").join("state.json");
        let state: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        [("agents", &state["agents"][SEAT]), ("teams", &state["teams"][TEAM]["agents"][SEAT])]
            .into_iter()
            .filter(|(_, row)| row.is_object())
            .map(|(copy, row)| (copy, row.clone()))
            .collect()
    }

    pub fn evidence(&self, receipt: &Value) -> String {
        let seat = self.seat();
        format!(
            "receipt={receipt} native_seat=(generation={:?}, status={:?}, session={:?}) launches={:?} inputs={:?} panes={:?}",
            seat.as_ref().map(|seat| seat.identity.generation.0),
            seat.as_ref().map(|seat| seat.status),
            seat.as_ref().and_then(|seat| seat.session.as_ref()).map(|binding| binding.native_session.as_str().to_owned()),
            std::fs::read_to_string(self.state.join("launches.log")).unwrap_or_default(),
            self.inputs(),
            self.server.panes(),
        )
    }
}

/// One JSON-RPC request on a served lab's tool-server connection; returns the response object.
pub fn mcp_request(
    mcp: &mut (std::fs::File, std::io::BufReader<std::fs::File>),
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    use std::io::BufRead;
    writeln!(mcp.0, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
    mcp.0.flush().unwrap();
    let mut line = String::new();
    mcp.1.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|_| json!({"no_response": line}))
}
