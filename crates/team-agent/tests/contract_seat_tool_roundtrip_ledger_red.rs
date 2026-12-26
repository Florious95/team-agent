//! A contract seat's real team-tool calls are counted. The shipped `team-agent contract-mcp`
//! records each successful `send_message`, `report_result` and `get_team_status` call as a
//! completed round trip on its connection, and never a refused one; `team-agent status --detail --json`
//! shows the result under the detail-only top-level `contract_seats` map while the nodes stay
//! nine fields. The seat's native process here is this test process, so the tool server it starts
//! passes the same native-ancestry fence a provider-launched server does; no tmux or provider runs.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;
use team_agent::contract_runtime::backend::{root_for, scope_for, Binding};
use team_agent::contract_runtime::config::RoleConfig;
use team_agent::contract_runtime::prompt::Prompt;
use team_agent_contract::contract::delivery::DeliveryEffect;
use team_agent_contract::contract::session::*;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::{
    digest,
    files::ScopedDirectory,
    process::{capture_process, fingerprint_file, resolve_cwd},
    transport::TargetReceipt,
};
use team_agent_contract::orchestration::store::*;

const TEAM: &str = "crew";
const SEAT: &str = "worker";
const SESSION: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

struct Fixture {
    root: PathBuf,
    binding: Binding,
    identity: InstanceIdentity,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Hermetic: nothing is inherited but the toolchain basics (the tool server finds tmux on PATH).
fn clean(command: &mut Command, home: &Path) {
    command.env_clear();
    for key in ["PATH", "TMPDIR", "TEAM_AGENT_TEST_TMP", "USER", "LANG"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("HOME", home);
}

impl Fixture {
    /// One codex_tui contract seat (current generation, a captured session) whose native process is
    /// this test process, plus a legacy peer that receives mailbox messages.
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!(
            "ta-c-ledger-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&raw).unwrap();
        let root = raw.canonicalize().unwrap();
        let cwd = resolve_cwd(&root).unwrap();
        let scope = scope_for(&cwd, TEAM).unwrap();
        let durable = root_for(&cwd.path, &scope);
        std::fs::create_dir_all(&durable).unwrap();
        let candidate = PathBuf::from(env!("CARGO_BIN_EXE_team-agent")).canonicalize().unwrap();
        let tmux = team_agent::contract_runtime::discovery::public_command("tmux").expect("tmux is required on PATH").entry;
        let binding = Binding {
            version: 1,
            workspace: cwd.clone(),
            team: TEAM.into(),
            scope: scope.clone(),
            endpoint: format!("framework:{}", scope.as_str()),
            candidate_sha256: fingerprint_file(&candidate, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap(),
            candidate,
            tmux,
            transport_root: root.join("native-store"),
        };
        drop(ProjectionStore::create(&binding.transport_root, scope.clone(), &binding.endpoint).unwrap());
        std::fs::write(durable.join("framework-binding.json"), serde_json::to_vec(&binding).unwrap()).unwrap();

        let team_dir = root.join(".team").join(TEAM);
        std::fs::create_dir_all(team_dir.join("agents")).unwrap();
        std::fs::write(team_dir.join("TEAM.md"), format!("---\nname: {TEAM}\n---\nFixture team.\n")).unwrap();
        let body = "Worker.";
        std::fs::write(team_dir.join("agents/worker.md"), format!("---\nname: worker\nprovider: codex\nmodel: first-model\n---\n{body}\n")).unwrap();

        let identity = InstanceIdentity {
            scope: scope.clone(),
            seat: SeatId::new(SEAT).unwrap(),
            instance: InstanceId::new("instance-first").unwrap(),
            generation: Generation(1),
        };
        let provider = ProviderId::new("codex_tui").unwrap();
        let text = "You are worker.".to_owned();
        let role = RoleConfig {
            id: identity.seat.clone(),
            provider: provider.clone(),
            source: team_dir.join("agents/worker.md"),
            role: "worker".into(),
            model: "first-model".into(),
            effort: None,
            bypass: false,
            cli_args: vec![],
            body: body.into(),
            prompt: Prompt { sha256: digest(text.as_bytes()), text, sources: vec![] },
        };
        std::fs::write(durable.join(format!("role-{SEAT}-instance-first.json")), serde_json::to_vec(&role).unwrap()).unwrap();

        // The native process of the seat: this test process, exactly as captured for a live carrier.
        let me = std::env::current_exe().unwrap().canonicalize().unwrap();
        let me_sha = fingerprint_file(&me, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap();
        let process = capture_process(std::process::id(), &me, me_sha, Duration::from_secs(10)).unwrap();
        let directory = ScopedDirectory::create(&root.join("native"), identity.clone()).unwrap();
        let endpoint = root.join("endpoint");
        std::fs::write(&endpoint, b"").unwrap();
        let endpoint_meta = {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::symlink_metadata(&endpoint).unwrap();
            (meta.dev(), meta.ino())
        };
        let native = NativeIdentity {
            version: "0.167.2".into(),
            harness: "codex".into(),
            ui: "tui".into(),
            platform: if cfg!(target_os = "macos") { Platform::MacOs } else { Platform::Linux },
            executable_sha256: me_sha,
        };
        let server_key = team_agent_contract::providers::codex::server_key(&identity);
        let binding_key = "fixture-binding-key".to_owned();
        let seat = SeatRecord {
            identity: identity.clone(),
            provider: provider.clone(),
            native: native.clone(),
            cwd: cwd.clone(),
            endpoint: endpoint.to_string_lossy().into_owned(),
            pane: "%1".into(),
            binding_key: binding_key.clone(),
            profile: "codex-tui-v1".into(),
            server_key,
            evidence_kind: EvidenceKind::Native,
            status: SeatStatus::Ready,
            process: Some(process.identity.clone()),
            physical: Some(TargetReceipt {
                directory: directory.receipt().clone(),
                endpoint: endpoint.clone(),
                socket_device: endpoint_meta.0,
                socket_inode: endpoint_meta.1,
                shared_endpoint: true,
                created_session: false,
                session: "$1".into(),
                window: "@1".into(),
                pane: "%1".into(),
                columns: 120,
                rows: 40,
                binding: binding_key,
                process: process.clone(),
                provider: provider.clone(),
                cwd: cwd.clone(),
                native: native.clone(),
                evidence_kind: EvidenceKind::Native,
                candidate_sha256: binding.candidate_sha256,
                native_session: Some(NativeSessionId::new(SESSION).unwrap()),
            }),
            session: Some(ResumeBinding {
                provider,
                native_session: NativeSessionId::new(SESSION).unwrap(),
                storage: SessionStorage::Local,
                cwd: cwd.clone(),
                native,
                source: identity.clone(),
                origin: CaptureOrigin::CurrentNativeSession,
                evidence_kind: EvidenceKind::Native,
                evidence_sha256: digest(SESSION.as_bytes()),
                backing: None,
            }),
            resources: vec![],
            workspace_resources: vec![],
            bootstrap_used: false,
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
            failure: None,
            recovery_failure: None,
            stop_receipt: None,
        };
        let mut store = ProjectionStore::open(&binding.transport_root, scope.clone(), &binding.endpoint).unwrap();
        store.fixture_put_seat(&seat).unwrap();
        store.fixture_put_operation(&operation).unwrap();
        drop(store);

        let worker = json!({
            "agent_id": SEAT, "provider": "codex_tui", "contract_provider": "codex_tui", "runtime_family": "contract",
            "status": "running", "contract_scope": scope.as_str(), "contract_instance": "instance-first",
            "generation": 1, "native_endpoint": endpoint, "native_pane": "%1", "pane_id": "%1",
            "model": "first-model", "owner_team_id": TEAM, "team_key": TEAM, "session_id": SESSION,
        });
        let peer = json!({"agent_id": "peer", "provider": "claude", "status": "running", "owner_team_id": TEAM});
        let team = json!({"team_key": TEAM, "team_id": TEAM, "team_dir": team_dir, "workspace": root,
            "status": "alive", "session_name": "team-crew", "agents": {SEAT: worker, "peer": peer}});
        let mut file = team.clone();
        file["active_team_key"] = json!(TEAM);
        file["teams"] = json!({ TEAM: team });
        std::fs::create_dir_all(root.join(".team/runtime")).unwrap();
        std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec_pretty(&file).unwrap()).unwrap();
        Self { root, binding, identity }
    }

    fn store(&self) -> ProjectionStore {
        ProjectionStore::open(&self.binding.transport_root, self.identity.scope.clone(), &self.binding.endpoint).unwrap()
    }

    /// The seat's tool server, started the way the provider starts it.
    fn server(&self) -> Server {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        clean(&mut command, &self.root);
        let mut child = command
            .args(["contract-mcp", "--workspace"])
            .arg(&self.root)
            .args(["--team", TEAM, "--seat", SEAT, "--instance", "instance-first", "--generation", "1"])
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut server = Server { child, input: Some(input), output, next: 0 };
        let init = server.request("initialize", json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}}));
        assert!(init.get("result").is_some(), "initialize: {init}");
        let list = server.request("tools/list", json!({}));
        assert!(list.get("result").is_some(), "tools/list: {list}");
        server
    }

    /// The tools this seat completed on its one current connection, as the ledger reports them.
    fn completed(&self) -> Vec<String> {
        let mut store = self.store();
        let connections = store.connections(&self.identity).unwrap();
        assert_eq!(connections.len(), 1, "one connection for the seat: {connections:?}");
        let mut tools: Vec<String> = store
            .completed_connection_tools(&self.identity, &connections[0].connection)
            .unwrap()
            .iter()
            .map(|tool| format!("{tool:?}"))
            .collect();
        tools.sort();
        tools
    }

    fn status(&self) -> Value {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        clean(&mut command, &self.root);
        let output = command.args(["status", "--detail", "--team", TEAM, "--json", "--workspace"]).arg(&self.root).current_dir(&self.root).output().unwrap();
        assert!(output.status.success(), "status: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Server {
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{}", json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("{method}: no response line {line:?}"))
    }
    /// The server handles one frame at a time and records a frame's facts after flushing its
    /// response, so answering one more request proves every earlier frame is fully recorded.
    fn settle(&mut self) {
        let list = self.request("tools/list", json!({}));
        assert!(list.get("result").is_some(), "tools/list: {list}");
    }
    /// One `tools/call`; returns (the JSON-RPC response, whether it is a successful tool result).
    fn call(&mut self, name: &str, arguments: Value) -> (Value, bool) {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        let ok = response["result"]["isError"] == json!(false);
        (response, ok)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.input.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn send(server: &mut Server) {
    let (response, ok) = server.call("send_message", json!({"to": "peer", "content": "hello peer", "mailbox": true}));
    assert!(ok, "send_message succeeds: {response}");
}

fn report(server: &mut Server) {
    let (response, ok) = server.call("report_result", json!({"summary": "work finished", "status": "done"}));
    assert!(ok, "report_result succeeds: {response}");
}

#[test]
fn r_successful_send_message_and_report_result_are_completed_round_trips() {
    let fixture = Fixture::new("business");
    let mut server = fixture.server();
    send(&mut server);
    report(&mut server);
    server.settle();
    assert_eq!(
        fixture.completed(),
        vec!["ReportResult".to_owned(), "SendMessage".to_owned()],
        "the host tool server counts both business tools once their responses are flushed"
    );
}

#[test]
fn r_successful_get_team_status_is_a_completed_round_trip() {
    let fixture = Fixture::new("status-tool");
    let mut server = fixture.server();
    let (response, ok) = server.call("get_team_status", json!({}));
    assert!(ok, "{response}");
    server.settle();
    assert_eq!(fixture.completed(), vec!["GetTeamStatus".to_owned()], "only the tool that was called counts");
}

#[test]
fn g_refused_calls_never_count() {
    let fixture = Fixture::new("refused");
    let mut server = fixture.server();
    let (unknown, ok) = server.call("spawn_agent", json!({}));
    assert!(!ok, "{unknown}");
    let (missing, ok) = server.call("send_message", json!({"to": "nobody-here", "content": "x", "mailbox": true}));
    assert!(!ok, "a send to an unknown member is a tool error: {missing}");
    server.settle();
    assert_eq!(fixture.completed(), Vec::<String>::new());
}

#[test]
fn g_refused_report_never_counts_and_a_corrected_retry_does() {
    let fixture = Fixture::new("refused-report");
    let mut server = fixture.server();
    let (refused, ok) = server.call("report_result", json!({"summary": "no status"}));
    assert!(!ok, "{refused}");
    let refused = refused.to_string();
    assert!(
        refused.contains("report_result requires non-empty string status and summary; missing or invalid: status"),
        "{refused}"
    );
    server.settle();
    assert_eq!(fixture.completed(), Vec::<String>::new());
    report(&mut server);
    server.settle();
    assert_eq!(fixture.completed(), vec!["ReportResult".to_owned()]);
}

#[test]
fn g_server_readiness_facts_are_recorded_on_the_connection() {
    let fixture = Fixture::new("ready");
    let mut server = fixture.server();
    server.settle();
    let mut store = fixture.store();
    let connection = store.connections(&fixture.identity).unwrap().remove(0);
    let facts = store.connection_facts(&fixture.identity, &connection.connection).unwrap();
    for fact in ["initialize_response_written", "tools_list_response_written"] {
        assert!(facts.iter().any(|known| known == fact), "{fact} in {facts:?}");
    }
}

#[test]
fn r_status_json_shows_the_round_trips_under_contract_seats() {
    let fixture = Fixture::new("status");
    let mut server = fixture.server();
    send(&mut server);
    report(&mut server);
    server.settle();
    let status = fixture.status();
    assert_eq!(
        status.get("contract_seats").and_then(|seats| seats.get(SEAT)),
        Some(&json!({
            "mcp_binding": "partial",
            "mcp_binding_source": "NativeToolRoundtrip",
            "mcp_tools": {"send_message": "observed", "report_result": "observed", "get_team_status": "unknown"},
            "bootstrap_used": false
        })),
        "status --detail --json contract_seats.worker while the seat's tool server is live: {status}"
    );
    // The nine node fields, plus the observation reason and next action a not fully observed
    // node already carries; the contract seat fields never enter a node.
    const CORE: [&str; 9] = ["name", "provider", "model", "effort", "runtime_status", "activity", "health", "session_name", "tmux_command"];
    for node in status["nodes"].as_array().unwrap() {
        let keys: Vec<&str> = node.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(CORE.iter().all(|key| keys.contains(key)), "every node keeps its nine fields: {node}");
        assert!(
            keys.iter().all(|key| CORE.contains(key) || matches!(*key, "observation_reason" | "next_action")),
            "nothing else enters a node, least of all mcp_*/bootstrap_used: {node}"
        );
    }
}

#[test]
fn r_status_json_shows_an_unverified_seat_that_called_nothing() {
    let fixture = Fixture::new("status-none");
    let _server = fixture.server();
    let status = fixture.status();
    assert_eq!(
        status.get("contract_seats").and_then(|seats| seats.get(SEAT)),
        Some(&json!({
            "mcp_binding": "unverified",
            "mcp_binding_source": null,
            "mcp_tools": {"send_message": "unknown", "report_result": "unknown", "get_team_status": "unknown"},
            "bootstrap_used": false
        })),
        "{status}"
    );
}

#[test]
fn g_this_fixture_projects_as_a_contract_seat() {
    let fixture = Fixture::new("projection");
    let mut server = fixture.server();
    server.settle();
    let projected = team_agent::contract_runtime::framework::project_seat(&fixture.root, TEAM, SEAT)
        .unwrap_or_else(|error| panic!("the native seat projection reads this fixture: {error:?}"));
    assert_eq!(
        (projected["contract_provider"].clone(), projected["session_id"].clone(), projected["bootstrap_used"].clone()),
        (json!("codex_tui"), json!(SESSION), json!(false)),
        "{projected}"
    );
    assert!(projected["mcp_tools"].is_object() && projected["mcp_binding"].is_string(), "{projected}");
}

#[test]
fn r_status_detail_always_carries_contract_seats() {
    let raw = std::env::temp_dir().join(format!("ta-c-ledger-legacy-{}", std::process::id()));
    std::fs::create_dir_all(raw.join(".team/runtime")).unwrap();
    let root = raw.canonicalize().unwrap();
    let state = json!({"active_team_key": "plain", "teams": {"plain": {"team_key": "plain", "team_id": "plain",
        "status": "stopped", "agents": {"alpha": {"owner_team_id": "plain", "status": "stopped", "provider": "claude"}}}}});
    std::fs::write(root.join(".team/runtime/state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    clean(&mut command, &root);
    let output = command.args(["status", "--detail", "--team", "plain", "--json", "--workspace"]).arg(&root).output().unwrap();
    let _ = std::fs::remove_dir_all(&root);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status.get("contract_seats"), Some(&json!({})), "a team without contract seats has an empty map: {status}");
}
