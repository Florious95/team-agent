#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "proc_guard.rs"]
mod proc_guard;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use team_agent::event_log::EventLog;
use team_agent::tmux_backend::TmuxBackend;
use team_agent::transport::{CaptureRange, PaneId, SessionName, Target, Transport, WindowName};

const EXPECTED_TOOLS: &[&str] = &["send_message", "report_result", "get_team_status"];

fn test_binary_path() -> PathBuf {
    let path = if let Ok(path) = std::env::var("CARGO_BIN_EXE_team-agent") {
        PathBuf::from(path)
    } else {
        std::env::current_exe()
            .expect("test executable path")
            .parent()
            .and_then(|deps| deps.parent())
            .map(|target| target.join("team-agent"))
            .expect("team-agent test binary path")
    };
    assert!(
        path.is_file(),
        "team-agent test binary does not exist: {}; run `cargo build -p team-agent --bin team-agent` first",
        path.display()
    );
    path
}

/// The pane shell stays alive as the carrier. Only JSON-RPC crosses the
/// FIFOs; the server gets native terminal coordinates and no seat claims.
fn rpc_pane_argv(
    workspace: &Path,
    channel: &Path,
    binary: &Path,
    capture: Option<&Path>,
) -> Vec<String> {
    std::fs::create_dir(channel).unwrap();
    assert!(Command::new("mkfifo")
        .current_dir(channel)
        .args(["input", "output"])
        .status()
        .unwrap()
        .success());
    vec![
        "sh".into(),
        "-c".into(),
        r#"stty -echo
if [ -n "$4" ]; then
    stty raw
    printf '\033[?2004h'
    cat </dev/tty >> "$4" &
else
    cat </dev/tty &
fi
# Wait for the next writer before reopening output so the previous
# reader always sees EOF, even when the shell loops before cat runs.
while :; do
    {
        env -i PATH="$(dirname "$2"):$PATH" HOME="$HOME" TMPDIR="$TMPDIR" TMUX="$TMUX" TMUX_PANE="$TMUX_PANE" \
            sh -c 'echo $$ > "$1/pid"; exec "$2" mcp-server --workspace "$3"' server "$1" "$2" "$3"
        echo $? > "$1/status"
    } < "$1/input" > "$1/output"
done"#
            .into(),
        "worker".into(),
        channel.display().to_string(),
        binary.display().to_string(),
        workspace.display().to_string(),
        capture
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
    ]
}

/// Publish the observed carrier before connecting the FIFOs. Preserve the
/// fixture's roster, other endpoints and shape (including large archives).
fn publish_seat(workspace: &Path, team: &str, seat: &str, socket: &Path, pane: &str) {
    let path = workspace.join(".team/runtime/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let info = TmuxBackend::with_runner_for_tmux_endpoint(
        Box::new(team_agent::tmux_backend::RealCommandRunner),
        socket.to_str().unwrap(),
    )
    .list_targets()
    .unwrap()
    .into_iter()
    .find(|info| info.pane_id.as_str() == pane)
    .expect("live MCP carrier");
    let owner = &mut state["teams"][team];
    let row = if seat == "leader" {
        assert_eq!(owner["leader"]["pane_id"], pane);
        owner["leader_receiver"] = json!({
            "mode": "direct_tmux", "status": "attached", "owner_epoch": 1,
            "leader_session_uuid": "fixture-leader", "tmux_socket": socket
        });
        &mut owner["leader_receiver"]
    } else {
        let row = &mut owner["agents"][seat];
        assert!(row.is_object(), "missing fixture seat {team}/{seat}");
        if row["provider"].is_null() {
            row["provider"] = json!("fake");
        }
        row
    };
    row["pane_id"] = json!(pane);
    row["pane_pid"] = json!(info.pane_pid.expect("carrier pid"));
    row["spawned_at"] = json!(chrono::Utc::now().to_rfc3339());
    row["tmux_socket"] = json!(socket);
    if state["active_team_key"] == team && state["agents"][seat].is_object() {
        state["agents"][seat] = state["teams"][team]["agents"][seat].clone();
    }
    std::fs::write(path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
}

/// Replace only the sender in a test-owned terminal, retaining its pane ID.
/// Direct delivery fixtures can keep recording any input to that pane.
pub fn bind_fixture_pane(
    workspace: &Path,
    team: &str,
    seat: &str,
    socket: &Path,
    pane: &str,
    capture: Option<&Path>,
) {
    let channel = workspace.join(format!(".rpc-{seat}"));
    let argv = rpc_pane_argv(workspace, &channel, &test_binary_path(), capture);
    let output = Command::new("tmux")
        .arg("-S")
        .arg(socket)
        .args(["respawn-pane", "-k", "-t", pane, "-c"])
        .arg(workspace)
        .args(argv)
        .output()
        .unwrap();
    assert!(output.status.success(), "respawn MCP carrier: {output:?}");
    publish_seat(workspace, team, seat, socket, pane);
}

/// A fixture without an existing terminal gets a private, reaped server.
pub struct McpPane(proc_guard::TmuxRoot);

impl McpPane {
    pub fn new(
        workspace: &Path,
        team: &str,
        seat: &str,
        binary: &Path,
        home: &Path,
        tmpdir: &Path,
    ) -> Self {
        let root = proc_guard::TmuxRoot::new();
        let socket = root.path().join("mcp.sock");
        let argv = rpc_pane_argv(workspace, &root.path().join("rpc"), binary, None);
        let output = Command::new("tmux")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home)
            .env("TMPDIR", tmpdir)
            .arg("-S")
            .arg(&socket)
            .args([
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-c",
            ])
            .arg(workspace)
            .args(argv)
            .output()
            .unwrap();
        assert!(output.status.success(), "spawn MCP carrier: {output:?}");
        let pane = String::from_utf8(output.stdout).unwrap();
        publish_seat(workspace, team, seat, &socket, pane.trim());
        Self(root)
    }

    pub fn connect(&self) -> std::process::Child {
        relay(&self.0.path().join("rpc"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("connect MCP stdio")
    }

    /// Read after a response: this is the exec'd MCP server, not the relay.
    pub fn server_pid(&self) -> u32 {
        std::fs::read_to_string(self.0.path().join("rpc/pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

pub struct McpSimHarness {
    workspace: PathBuf,
    backend: TmuxBackend,
    tmux_root: proc_guard::TmuxRoot,
    session: SessionName,
    panes: BTreeMap<String, PaneId>,
}

impl Default for McpSimHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl McpSimHarness {
    pub fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let run_tag = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after unix epoch")
                .as_nanos()
        );
        let workspace = std::env::temp_dir().join(format!(
            "ta-rs-mcp-sim-{run_tag}-{}",
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = std::fs::canonicalize(workspace).unwrap();
        let tmux_root = proc_guard::TmuxRoot::new();
        let backend = TmuxBackend::with_runner_for_tmux_endpoint(
            Box::new(team_agent::tmux_backend::RealCommandRunner),
            tmux_root.path().join("sim.sock").to_str().unwrap(),
        );
        let session = SessionName::new(format!(
            "team-mcp-sim-{run_tag}-{}",
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut harness = Self {
            workspace,
            backend,
            tmux_root,
            session,
            panes: BTreeMap::new(),
        };
        harness.spawn_pane("leader", true);
        harness.spawn_pane("worker_a", false);
        harness.spawn_pane("worker_b", false);
        harness.spawn_pane("worker_c", false);
        harness.spawn_pane("team_b_leader", false);
        harness.seed_state();
        // M4: no SQLite message store fixture (MessageStore::open is retired).
        harness
    }

    pub fn spawn_mcp_client(&self, worker_id: &str, owner_team_id: &str) -> McpClient {
        spawn_mcp_client_with_catalog_check(&self.workspace, worker_id, owner_team_id, true, Some(self.tmux_root.path()))
    }

    pub fn workspace_path(&self) -> &Path {
        &self.workspace
    }

    pub fn prepare_collect(&self) {
        std::fs::write(
            self.workspace.join("team.spec.yaml"),
            "version: 1\nteam:\n  name: mcp-sim\n",
        )
        .expect("seed collect spec in the existing MCP simulation fixture");
    }

    pub fn workspace_display(&self) -> String {
        self.workspace.to_string_lossy().to_string()
    }

    pub fn state_value(&self) -> Value {
        team_agent::state::persist::load_runtime_state(&self.workspace).unwrap()
    }

    /// M4: station send delivers synchronously; there is no legacy pump to drive.
    pub fn drive_delivery_once(&self) {
        std::thread::sleep(Duration::from_millis(150));
    }

    pub fn drive_delivery_twice(&self) {
        self.drive_delivery_once();
        self.drive_delivery_once();
    }

    pub fn pane_text(&self, name: &str) -> String {
        let pane = self
            .panes
            .get(name)
            .unwrap_or_else(|| panic!("unknown pane {name}"));
        self.backend
            .capture(&Target::Pane(pane.clone()), CaptureRange::Full)
            .unwrap()
            .text
    }

    pub fn pane_contains_count(&self, name: &str, needle: &str) -> usize {
        self.pane_text(name).matches(needle).count()
    }

    pub fn events_text(&self) -> String {
        std::fs::read_to_string(
            self.workspace
                .join(".team")
                .join("logs")
                .join("events.jsonl"),
        )
        .unwrap_or_default()
    }

    pub fn clear_leader_receiver_binding(&self) {
        let mut state = team_agent::state::persist::load_runtime_state(&self.workspace).unwrap();
        for key in ["leader_receiver", "team_owner"] {
            if let Some(obj) = state.get_mut(key).and_then(Value::as_object_mut) {
                obj.remove("pane_id");
            }
        }
        team_agent::state::persist::save_runtime_state(&self.workspace, &state).unwrap();
    }

    pub fn bind_leader_receiver_to_team(&self, team_key: &str) {
        let mut state = team_agent::state::persist::load_runtime_state(&self.workspace).unwrap();
        let receiver = state
            .get("leader_receiver")
            .cloned()
            .expect("seeded top-level leader receiver");
        state
            .get_mut("teams")
            .and_then(Value::as_object_mut)
            .and_then(|teams| teams.get_mut(team_key))
            .and_then(Value::as_object_mut)
            .expect("seeded owner team entry")
            .insert("leader_receiver".to_string(), receiver);
        team_agent::state::persist::save_runtime_state(&self.workspace, &state).unwrap();
    }


    /// M4: the SQLite message store is retired and never created. These helpers keep their
    /// negative oracles honest: with no legacy `team.db` there are no rows; if one exists
    /// (a planted or historical file) it is read read-only, never initialized.
    fn legacy_db(&self) -> Option<rusqlite::Connection> {
        let path = team_agent::model::paths::runtime_dir(&self.workspace).join("team.db");
        if !path.exists() {
            return None;
        }
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
    }

    pub fn message_rows_containing(&self, needle: &str) -> Vec<MessageRow> {
        let Some(conn) = self.legacy_db() else { return Vec::new() };
        let mut stmt = conn
            .prepare(
                "select message_id, owner_team_id, sender, recipient, status, content
                 from messages
                 order by created_at, message_id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok(MessageRow {
                    message_id: row.get(0)?,
                    owner_team_id: row.get(1)?,
                    sender: row.get(2)?,
                    recipient: row.get(3)?,
                    status: row.get(4)?,
                    content: row.get(5)?,
                })
            })
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>()
            .unwrap()
            .into_iter()
            .filter(|row| row.content.contains(needle))
            .collect()
    }

    pub fn result_row(&self, result_id: &str) -> Option<ResultRow> {
        let conn = self.legacy_db()?;
        conn.query_row(
            "select result_id, owner_team_id, task_id, agent_id, envelope, status
             from results where result_id = ?1",
            [result_id],
            |row| {
                Ok(ResultRow {
                    result_id: row.get(0)?,
                    owner_team_id: row.get(1)?,
                    task_id: row.get(2)?,
                    agent_id: row.get(3)?,
                    envelope: row.get(4)?,
                    status: row.get(5)?,
                })
            },
        )
        .optional()
        .unwrap()
    }

    pub fn scheduled_event_count(&self) -> i64 {
        let Some(conn) = self.legacy_db() else { return 0 };
        conn.query_row("select count(*) from scheduled_events", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn spawn_pane(&mut self, name: &str, first: bool) {
        let window = WindowName::new(name);
        let channel = self.workspace.join(format!(".rpc-{name}"));
        let argv = rpc_pane_argv(&self.workspace, &channel, &test_binary_path(), None);
        let env = BTreeMap::new();
        let result = if first {
            self.backend
                .spawn_first(&self.session, &window, &argv, &self.workspace, &env)
        } else {
            self.backend
                .spawn_into(&self.session, &window, &argv, &self.workspace, &env)
        }
        .unwrap();
        self.panes.insert(name.to_string(), result.pane_id);
    }

    fn seed_state(&self) {
        let leader_pane = self.panes["leader"].as_str();
        let worker_a = self.panes["worker_a"].as_str();
        let worker_b = self.panes["worker_b"].as_str();
        let worker_c = self.panes["worker_c"].as_str();
        let session_name = self.session.as_str();
        // Workers and leader have distinct live panes with a process witness per seat.
        // Owner-team delivery projects `teams.<owner>` as the inject view
        // (`project_top_level_view`). Nested teamA must therefore carry the
        // same session_name and worker pane/window bindings as the current
        // derived snapshot; status-only nested agents make peer broadcast
        // persist rows but resolve SessionWindow with an empty session, so
        // worker_b/worker_c panes never show the canary. Leader inject still
        // uses top-level `leader_receiver` via carry; do not copy that into
        // nested teamA (`clear_leader_receiver_binding` only clears top-level).
        let mut agents = json!({
            "worker_a": {
                "provider": "fake",
                "status": "running",
                "window": "worker_a",
                "pane_id": worker_a
            },
            "worker_b": {
                "provider": "fake",
                "status": "running",
                "window": "worker_b",
                "pane_id": worker_b
            },
            "worker_c": {
                "provider": "fake",
                "status": "running",
                "window": "worker_c",
                "pane_id": worker_c
            }
        });
        for pane in self.backend.list_targets().unwrap() {
            for agent in agents.as_object_mut().unwrap().values_mut() {
                if agent["pane_id"] == pane.pane_id.as_str() {
                    agent["pane_pid"] = json!(pane.pane_pid.unwrap());
                    agent["spawned_at"] = json!(chrono::Utc::now().to_rfc3339());
                }
            }
        }
        team_agent::state::persist::save_runtime_state(
            &self.workspace,
            &json!({
                "active_team_key": "teamA",
                "tmux_socket": self.tmux_root.path().join("sim.sock"),
                "session_name": session_name,
                "leader": {"id": "leader"},
                "team_owner": {
                    "owner_epoch": 1,
                    "pane_id": leader_pane,
                    "leader_session_uuid": "leader-session-team-a"
                },
                "leader_receiver": {
                    "mode": "direct_tmux",
                    "tmux_socket": self.tmux_root.path().join("sim.sock"),
                    "owner_epoch": 1,
                    "pane_id": leader_pane,
                    "provider": "codex",
                    "leader_session_uuid": "leader-session-team-a"
                },
                "agents": agents,
                "teams": {
                    "teamA": {
                        "session_name": session_name,
                        "tmux_socket": self.tmux_root.path().join("sim.sock"),
                        "agents": agents,
                        "tasks": [
                            {"id": "task_mcp", "assignee": "worker_a", "status": "pending"}
                        ]
                    },
                    "teamB": {
                        "agents": {
                            "worker_x": {"status": "running"}
                        }
                    }
                },
                "tasks": [
                    {"id": "task_mcp", "assignee": "worker_a", "status": "pending"}
                ]
            }),
        )
        .unwrap();
    }
}

impl Drop for McpSimHarness {
    fn drop(&mut self) {
        let _ = self.backend.kill_session(&self.session);
        self.backend.kill_server();
        self.tmux_root.close();
        let _ = std::fs::remove_dir_all(&self.workspace);
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MessageRow {
    pub message_id: String,
    pub owner_team_id: Option<String>,
    pub sender: String,
    pub recipient: String,
    pub status: String,
    pub content: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ResultRow {
    pub result_id: String,
    pub owner_team_id: Option<String>,
    pub task_id: String,
    pub agent_id: String,
    pub envelope: String,
    pub status: String,
}

pub struct McpClient {
    #[cfg(unix)]
    _child: proc_guard::FixtureGroup,
    #[cfg(not(unix))]
    _child: std::process::Child,
    stdin: ChildStdin,
    stdout_rx: Receiver<String>,
    next_id: i64,
    spawn_spec: McpSpawnSpec,
    trace_path: PathBuf,
}

/// Keep an actual stdio helper alive for positive delivery tests that require
/// MCP readiness. The real initialize/tools-list writer publishes the receipt;
/// the calling test process is its controlled carrier, not a guessed native PID.
pub fn ready_delivery_worker(
    workspace: &Path,
    state: &mut Value,
    owner: &str,
    worker: &str,
    pane: &str,
) -> (McpClient, team_agent::transport::PaneInfo) {
    let workspace = workspace.canonicalize().unwrap();
    let carrier = std::process::id();
    let config = workspace.join(".team/runtime/mcp").join(format!("{worker}.json"));
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "mcpServers": {"team_orchestrator": {
                "command": test_binary_path().canonicalize().unwrap(),
                "args": ["mcp-server", "--workspace", workspace]
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    state["team_key"] = json!(owner);
    state["active_team_key"] = json!(owner);
    let agent = &mut state["agents"][worker];
    agent["mcp_config"] = json!(config);
    agent["pane_id"] = json!(pane);
    agent["pane_pid"] = json!(carrier);
    agent["spawned_at"] = json!((chrono::Utc::now() - chrono::Duration::seconds(10)).to_rfc3339());
    let window = agent["window"].as_str().unwrap_or(worker).to_string();
    let session = state["session_name"].as_str().unwrap().to_string();
    if state["teams"][owner].is_object() {
        state["teams"][owner]["agents"][worker] = state["agents"][worker].clone();
    }
    team_agent::state::persist::save_runtime_state(&workspace, state).unwrap();
    let mut client = spawn_mcp_client(&workspace, worker, owner);
    let observed_at = std::time::Instant::now();
    // Publication hashes the selected file and running image under separate
    // 10s production budgets. Observe both, plus bounded publication margin;
    // never replace the exact receipt predicate with elapsed time.
    let deadline = observed_at + Duration::from_secs(30);
    loop {
        let ready = std::fs::read_dir(workspace.join(".team/runtime/mcp-handshakes"))
            .into_iter().flatten().flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| std::fs::read(entry.path()).ok())
            .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .any(|value| value["owner"] == owner && value["agent"] == worker
                && value["server"]["identity"]["pid"] == client._child.id());
        if ready { break; }
        assert!(std::time::Instant::now() < deadline,
            "actual stdio helper did not publish its handshake: mcp_events={:?}, child_status={:?}, image_bytes={:?}",
            EventLog::new(&workspace).tail(0).unwrap().into_iter()
                .filter(|event| event["event"].as_str().is_some_and(|name| name.starts_with("mcp.")))
                .collect::<Vec<_>>(),
            client._child.try_wait(),
            std::fs::metadata(test_binary_path()).map(|metadata| metadata.len()));
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!("CONTROLLED_MCP_READY elapsed_ms={} image_bytes={:?}", observed_at.elapsed().as_millis(), std::fs::metadata(test_binary_path()).map(|metadata| metadata.len()));
    (client, team_agent::transport::PaneInfo {
        pane_id: PaneId::new(pane), session: SessionName::new(session),
        window_index: None, window_name: Some(WindowName::new(window)),
        pane_index: None, tty: None, current_command: None,
        current_path: Some(workspace), active: true, pane_pid: Some(carrier),
        leader_env: BTreeMap::new(),
    })
}

// Direct-workspace entry point; not every harness consumer needs it.
#[allow(dead_code)]
pub fn spawn_mcp_client(workspace: &Path, worker_id: &str, owner_team_id: &str) -> McpClient {
    spawn_mcp_client_with_catalog_check(workspace, worker_id, owner_team_id, true, None)
}

pub fn spawn_mcp_client_without_catalog_check(
    workspace: &Path,
    worker_id: &str,
    owner_team_id: &str,
) -> McpClient {
    spawn_mcp_client_with_catalog_check(workspace, worker_id, owner_team_id, false, None)
}

/// Connect to the controlled provider's child. Direct-workspace tests
/// without a simulated terminal run the actual server as a direct child.
pub fn mcp_stdio_command(
    workspace: &Path,
    worker: &str,
    program: &str,
    args: &[String],
) -> Command {
    let channel = workspace.join(format!(".rpc-{worker}"));
    if !channel.is_dir() {
        let mut command = Command::new(program);
        command.args(args);
        return command;
    }
    assert_eq!(
        Path::new(program).canonicalize().unwrap(),
        test_binary_path().canonicalize().unwrap()
    );
    assert_eq!(
        args,
        ["mcp-server", "--workspace", workspace.to_str().unwrap()]
    );
    relay(&channel)
}

fn relay(channel: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            r#"cat < "$1/output" &
cat > "$1/input"
wait
exit "$(cat "$1/status")""#,
            "rpc",
        ])
        .arg(channel);
    command
}

fn spawn_mcp_client_with_catalog_check(
    workspace: &Path,
    worker_id: &str,
    _owner_team_id: &str,
    check_catalog: bool,
    tmux_root: Option<&Path>,
) -> McpClient {
    let program = test_binary_path().to_string_lossy().into_owned();
    let args = vec![
        "mcp-server".to_string(),
        "--workspace".to_string(),
        workspace.to_string_lossy().to_string(),
    ];
    let mut env = BTreeMap::new();
    if let Some(root) = tmux_root {
        env.insert("TMUX_TMPDIR".into(), root.to_string_lossy().into_owned());
    }
    let trace_path = workspace
        .join(".team")
        .join("test-evidence")
        .join(format!("mcp-rpc-{worker_id}.jsonl"));
    let _ = std::fs::remove_file(&trace_path);
    let mut command = mcp_stdio_command(workspace, worker_id, &program, &args);
    command.envs(&env);
    // Each tool call runs the `team-agent` found on PATH: the build under test.
    let dir = test_binary_path()
        .parent()
        .expect("test binary directory")
        .to_path_buf();
    command.env(
        "PATH",
        std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .expect("PATH"),
    );
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    let mut child = proc_guard::FixtureGroup::spawn(&mut command, workspace, Duration::from_secs(120));
    #[cfg(not(unix))]
    let mut child = command.spawn().expect("spawn team-agent mcp-server");
    let stdin = child.stdin.take().expect("mcp stdin");
    let stdout = child.stdout.take().expect("mcp stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut client = McpClient {
        _child: child,
        stdin,
        stdout_rx: rx,
        next_id: 1,
        spawn_spec: McpSpawnSpec { program, args, env },
        trace_path,
    };
    client.assert_initialize();
    if check_catalog {
        client.assert_tools_catalog();
    }
    client
}

impl McpClient {
    pub fn spawn_spec(&self) -> &McpSpawnSpec {
        &self.spawn_spec
    }

    pub fn trace_path(&self) -> &Path {
        &self.trace_path
    }

    pub fn trace_entries(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.trace_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value) -> McpToolCall {
        let raw = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        let result = raw
            .get("result")
            .unwrap_or_else(|| panic!("tools/call response missing result: {raw}"));
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let body = serde_json::from_str(text).unwrap_or_else(|_| json!({"raw_text": text}));
        McpToolCall {
            raw: raw.clone(),
            body,
            is_error,
        }
    }

    pub fn tools_list(&mut self) -> Value {
        self.rpc("tools/list", json!({}))["result"]["tools"].clone()
    }

    fn assert_initialize(&mut self) {
        let init = self.rpc("initialize", json!({"protocolVersion": "2024-11-05"}));
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            json!("team_orchestrator"),
            "MCP initialize must expose the Team Agent server identity; init={init}"
        );
    }

    fn assert_tools_catalog(&mut self) {
        let listed = self.tools_list();
        let tools = listed
            .as_array()
            .unwrap_or_else(|| panic!("tools/list returned no tools array: {listed}"))
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect::<BTreeSet<_>>();
        let expected = EXPECTED_TOOLS.iter().copied().collect::<BTreeSet<_>>();
        assert_eq!(
            tools, expected,
            "MCP tools/list must expose only the three retained Team Agent tools; listed={listed}"
        );
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        writeln!(self.stdin, "{request}").expect("write json-rpc request");
        self.stdin.flush().expect("flush json-rpc request");
        // 0.3.28-final E55 + send false-negative hardening: strict
        // consumption gate retries 3× with ~2s Phase-1 timeout + a 1.2s
        // Phase-2 poll per attempt. report_result can synchronously retry
        // leader delivery, and broadcast paths may fan out serially. Keep the
        // MCP harness above that bare-shell fixture wall-clock.
        let line = self
            .stdout_rx
            .recv_timeout(Duration::from_secs(75))
            .unwrap_or_else(|_| panic!("timed out waiting for MCP response to {method}"));
        let value: Value = serde_json::from_str(&line).unwrap_or_else(|err| {
            panic!("invalid JSON-RPC response for {method}: {err}; line={line}")
        });
        assert!(
            value.get("error").is_none(),
            "JSON-RPC method {method} returned protocol error: {value}"
        );
        self.record_trace(&request, &value);
        value
    }

    fn record_trace(&self, request: &Value, response: &Value) {
        if let Some(parent) = self.trace_path.parent() {
            std::fs::create_dir_all(parent).expect("create mcp trace dir");
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.trace_path)
            .expect("open mcp rpc trace");
        writeln!(
            file,
            "{}",
            json!({
                "request": request,
                "response": response,
            })
        )
        .expect("write mcp rpc trace");
    }
}

#[cfg(not(unix))]
impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self._child.kill();
        let _ = self._child.wait();
    }
}

#[derive(Debug, Clone)]
pub struct McpToolCall {
    pub raw: Value,
    pub body: Value,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct McpSpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}
