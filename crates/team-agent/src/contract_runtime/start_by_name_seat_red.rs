//! Start by name observes the seat first, whatever its kind. A contract seat (a provider leaf such
//! as `codex_tui`, `claude_tui` or `pi_tui`) whose native runtime shows its recorded generation on
//! the carrier its row records is live exactly like a verified legacy seat: a repeat start answers
//! `already_running` and spawns nothing, never the unverified refusal. A contract seat whose
//! provider process has exited is recovered (stopped through the stop contract, then started
//! again), never refused as unverified. Every path that creates or adopts a carrier records that
//! carrier's `pane_pid`, exact `pane_birth_identity` and a fresh `spawned_at` in both copies of the
//! seat row, and no value of an earlier carrier survives there. Recording that carrier never moves the
//! team's session owner generation: a team whose state records no explicit generation (a leader's
//! launch team, such as `current`) keeps the generation its seat's start claimed the session with.
//!
//! Fixture: a real tmux server on a private socket holds the seat's pane, whose process is the
//! carrier, with the pane's owner binding and the session owner marker the runtime writes. The
//! native store holds the committed startup exactly as a live launch leaves it: the seat status
//! stays `Starting` after a successful start. `codex` is a local wrapper that only answers its
//! version and model catalog, and no real provider runs.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
use super::{backend::{self, Binding}, config::RoleConfig, discovery, prompt::Prompt};
use crate::lifecycle::role_config::RoleConfigPatch;
use crate::lifecycle::seat_start::{self, SessionPolicy, StartRequest};
use crate::model::ids::AgentId;
use crate::transport::Transport;
use serde_json::{json, Value};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use team_agent_contract::contract::delivery::DeliveryEffect;
use team_agent_contract::contract::session::CwdIdentity;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::{
    digest, digest_hex,
    files::ScopedDirectory,
    process::{capture_process, fingerprint_file, process_birth_identity, resolve_cwd, sample_process, ProcessStamp, ProcessState},
    transport::TargetReceipt,
};
use team_agent_contract::orchestration::store::*;

const TEAM: &str = "named";
const SEAT: &str = "worker";
const SESSION: &str = "team-named";
const GENERATION: &str = "named-generation-1";

struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
impl RestoreEnv {
    fn capture() -> Self {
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

/// A private tmux server; killed with the fixture.
struct TmuxServer {
    tmux: PathBuf,
    socket: PathBuf,
}
impl TmuxServer {
    fn run(&self, args: &[&str]) -> std::process::Output {
        std::process::Command::new(&self.tmux).arg("-f").arg("/dev/null").arg("-S").arg(&self.socket)
            .args(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }
    fn panes(&self) -> Vec<String> {
        self.ok(&["list-panes", "-a", "-F", "#{pane_id} #{window_name} #{pane_pid}"])
            .lines().map(str::to_owned).collect()
    }
}
impl Drop for TmuxServer {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
    }
}

/// The seat's pane: `(session id, window id, pane id, pane pid)`.
struct Pane {
    window: String,
    pane: String,
    pid: u32,
    session: String,
}

struct Fixture {
    root: PathBuf,
    cwd: CwdIdentity,
    binding: Binding,
    team_dir: PathBuf,
    server: TmuxServer,
    pane: Pane,
    process: ProcessStamp,
    /// The team's explicit `generation` in the runtime state; a leader's launch team records none.
    generation: Option<&'static str>,
    _env: RestoreEnv,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.server.run(&["kill-server"]);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Fixture {
    /// A workspace whose team session runs on a private tmux server, with one pane named `SEAT`
    /// running `engine` (a symlink to `sleep`, so its argv[0] names the provider).
    fn new(label: &str, engine: &str, role_document: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let env = RestoreEnv::capture();
        std::env::set_var("TMPDIR", "/tmp");
        let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = Path::new("/tmp").canonicalize().unwrap();
        let root = tmp.join(format!("ta-sbn-{label}-{}-{serial}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let wrappers = root.join("wrappers");
        let engines = root.join("engines");
        let home = root.join("home");
        for path in [&wrappers, &engines, &home] {
            std::fs::create_dir(path).unwrap();
        }
        write_executable(
            &wrappers.join("codex"),
            "#!/bin/sh\ncase \"$*\" in\n --version) echo 'codex-cli 0.167.2';;\n 'debug models') echo '{\"models\":[{\"slug\":\"first-model\",\"visibility\":\"list\",\"supported_reasoning_levels\":[]}]}' ;;\n *) exit 99;;\nesac\n",
        );
        let sleep = PathBuf::from("/bin/sleep").canonicalize().unwrap();
        for name in ["codex", "claude"] {
            std::os::unix::fs::symlink(&sleep, engines.join(name)).unwrap();
        }
        std::env::set_var("PATH", format!("{}:{}:{}", wrappers.display(), engines.display(), std::env::var("PATH").unwrap_or_default()));
        std::env::set_var("HOME", &home);

        let cwd = resolve_cwd(&root).unwrap();
        let scope = backend::scope_for(&cwd, TEAM).unwrap();
        let durable = backend::root_for(&cwd.path, &scope);
        std::fs::create_dir_all(&durable).unwrap();
        let candidate = std::env::current_exe().unwrap().canonicalize().unwrap();
        let tmux = discovery::executable("tmux").expect("tmux is required on PATH");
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
        std::fs::write(team_dir.join("agents").join(format!("{SEAT}.md")), role_document).unwrap();

        let sockets = root.join("x");
        std::fs::DirBuilder::new().mode(0o700).create(&sockets).unwrap();
        let server = TmuxServer { tmux, socket: sockets.join("s") };
        let engine = engines.join(engine);
        let created = server.ok(&["new-session", "-d", "-s", SESSION, "-n", SEAT, "-x", "120", "-y", "40", "-P", "-F",
            "#{session_id}\t#{window_id}\t#{pane_id}\t#{pane_pid}", engine.to_str().unwrap(), "300"]);
        let fields: Vec<&str> = created.trim_end().split('\t').collect();
        let pane = Pane { session: fields[0].into(), window: fields[1].into(), pane: fields[2].into(), pid: fields[3].parse().unwrap() };
        // A second window keeps the team session (and its server) when the seat's window is killed.
        server.ok(&["new-window", "-d", "-t", SESSION, "-n", "peer", sleep.to_str().unwrap(), "300"]);
        let engine_sha = fingerprint_file(&sleep, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap();
        let mut process = None;
        wait_for("the seat's carrier image", || {
            process = capture_process(pane.pid, &sleep, engine_sha, Duration::from_secs(2)).ok();
            process.is_some()
        });
        crate::tmux_backend::TmuxBackend::for_tmux_endpoint(server.socket.to_str().unwrap())
            .set_session_owner_with_generation(&crate::transport::SessionName::new(SESSION), &cwd.path, TEAM, GENERATION)
            .unwrap();
        Self { root, cwd, binding, team_dir, server, pane, process: process.unwrap(), generation: Some(GENERATION), _env: env }
    }

    fn request(&self) -> StartRequest {
        StartRequest {
            workspace: self.root.clone(),
            team: Some(TEAM.into()),
            agent: AgentId::new(SEAT),
            role_file: None,
            patch: RoleConfigPatch::default(),
            session: SessionPolicy::Preserve,
        }
    }

    /// Persist the runtime state: the team record and its `teams` mirror hold the same seat row.
    fn state(&self, row: Value) {
        let mut team = json!({"team_key":TEAM,"active_team_key":TEAM,"team_dir":self.team_dir,"workspace":self.root,
            "status":"alive","session_name":SESSION,"tmux_endpoint":self.server.socket,"agents":{SEAT: row}});
        if let Some(generation) = self.generation {
            team["generation"] = json!(generation);
        }
        let mut file = team.clone();
        file["teams"] = json!({ TEAM: team });
        let path = crate::state::persist::runtime_state_path(&self.root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
    }

    fn rows(&self) -> (Value, Value) {
        let state: Value = serde_json::from_slice(
            &std::fs::read(crate::state::persist::runtime_state_path(&self.root)).unwrap()).unwrap();
        (state["agents"][SEAT].clone(), state["teams"][TEAM]["agents"][SEAT].clone())
    }

    /// A committed contract seat on the pane, as a successful native start leaves it.
    /// `tamper_binding` records a pane owner binding other than the one on the pane.
    fn contract_seat(label: &str, tamper_binding: bool) -> Self {
        Self::contract_seat_in(label, tamper_binding, false)
    }

    /// The same committed seat, but its own start created the team session, which carries no owner
    /// marker yet, in a team whose state records no explicit generation (a leader's launch team).
    fn contract_seat_in_team_without_generation(label: &str) -> Self {
        Self::contract_seat_in(label, false, true)
    }

    fn contract_seat_in(label: &str, tamper_binding: bool, created_session: bool) -> Self {
        let mut fixture = Self::new(label, "codex", "---\nname: worker\nprovider: codex_tui\nmodel: first-model\n---\nWorker.\n");
        if created_session {
            fixture.generation = None;
            for option in ["@team_agent_owner_workspace", "@team_agent_owner_team", "@team_agent_owner_generation"] {
                fixture.server.ok(&["set-option", "-u", "-t", SESSION, option]);
            }
        }
        let provider = ProviderId::new("codex_tui").unwrap();
        let discovered = discovery::discover_runtime(&provider, &fixture.root).unwrap();
        let identity = InstanceIdentity {
            scope: fixture.binding.scope.clone(),
            seat: SeatId::new(SEAT).unwrap(),
            instance: InstanceId::new("instance-first").unwrap(),
            generation: Generation(1),
        };
        let directory = ScopedDirectory::create(&fixture.root.join("native"), identity.clone()).unwrap();
        let owner = directory.receipt();
        let socket = std::fs::symlink_metadata(&fixture.server.socket).unwrap();
        let signature = digest_hex(digest(format!("{}:{}:{}:{}:{}:{}", owner.owner.scope.as_str(), owner.owner.seat.as_str(),
            owner.owner.instance.as_str(), owner.owner.generation.0, owner.device, owner.inode).as_bytes()));
        let binding_key = digest_hex(digest(format!("shared-v1:{signature}:{}:{}:{created_session}:{}",
            socket.dev(), socket.ino(), fixture.server.socket.display()).as_bytes()));
        let on_pane = if tamper_binding { digest_hex(digest(b"another owner")) } else { binding_key.clone() };
        fixture.server.ok(&["set-option", "-p", "-t", &fixture.pane.pane, "@tac_binding", &on_pane]);
        let process = fixture.process.clone();
        let seat = SeatRecord {
            identity: identity.clone(),
            provider: provider.clone(),
            native: discovered.native.clone(),
            cwd: fixture.cwd.clone(),
            endpoint: fixture.server.socket.to_string_lossy().into_owned(),
            pane: fixture.pane.pane.clone(),
            binding_key: binding_key.clone(),
            profile: "codex-tui-v1".into(),
            server_key: "fixture".into(),
            evidence_kind: EvidenceKind::Native,
            // A live native start commits with the seat still `Starting`; nothing advances it later.
            status: SeatStatus::Starting,
            process: Some(process.identity.clone()),
            physical: Some(TargetReceipt {
                directory: owner.clone(),
                endpoint: fixture.server.socket.clone(),
                socket_device: socket.dev(),
                socket_inode: socket.ino(),
                shared_endpoint: true,
                created_session,
                session: fixture.pane.session.clone(),
                window: fixture.pane.window.clone(),
                pane: fixture.pane.pane.clone(),
                columns: 120,
                rows: 40,
                binding: binding_key,
                process,
                provider: provider.clone(),
                cwd: fixture.cwd.clone(),
                native: discovered.native.clone(),
                evidence_kind: EvidenceKind::Native,
                candidate_sha256: fixture.binding.candidate_sha256,
                native_session: None,
            }),
            session: None,
            resources: vec![],
            workspace_resources: vec![],
            bootstrap_used: false,
        };
        let operation = OperationRecord {
            id: OperationId::new("start-instance-first").unwrap(),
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
        let mut store = ProjectionStore::open(&fixture.binding.transport_root, fixture.binding.scope.clone(), &fixture.binding.endpoint).unwrap();
        store.fixture_put_seat(&seat).unwrap();
        store.fixture_put_operation(&operation).unwrap();
        drop(store);
        let body = "Worker.".to_string();
        backend::write_role(&fixture.binding, &identity, &RoleConfig {
            id: SeatId::new(SEAT).unwrap(),
            provider,
            source: fixture.team_dir.join("agents").join(format!("{SEAT}.md")),
            role: SEAT.into(),
            model: "first-model".into(),
            effort: None,
            bypass: false,
            body: body.clone(),
            prompt: Prompt { text: body.clone(), sha256: digest(body.as_bytes()), sources: vec![] },
        }).unwrap();
        // The row as the contract projection writes it after that start.
        fixture.state(json!({
            "agent_id": SEAT, "provider": "codex_tui", "contract_provider": "codex_tui", "runtime_family": "contract",
            "status": "running", "contract_scope": fixture.binding.scope.as_str(), "contract_instance": "instance-first",
            "generation": 1, "native_endpoint": fixture.server.socket, "native_pane": fixture.pane.pane,
            "pane_id": fixture.pane.pane, "tmux_endpoint": fixture.server.socket, "window": null, "session_name": null,
            "model": "first-model", "owner_team_id": TEAM, "team_key": TEAM, "session_id": null,
            "session_observation": "unobserved",
        }));
        fixture
    }

    fn kill_seat_window(&self) {
        self.server.ok(&["kill-window", "-t", &self.pane.window]);
        wait_for("the seat's carrier to exit", || sample_process(&self.process) != ProcessState::Alive);
    }
}

/// What a native start does once its startup has committed: claim the session it created, then
/// publish the seat (the publication path that fresh start, resume and team restart share).
fn commit_and_publish(fixture: &Fixture) -> Result<(), String> {
    let seat = SeatId::new(SEAT).unwrap();
    backend::bind_workspace_session(&fixture.root, TEAM, &seat).map_err(|error| format!("start commit: {error:?}"))?;
    super::commands::publish_at(&fixture.root, TEAM, &seat, false).map(drop).map_err(|error| format!("publication: {error:?}"))
}

fn describe_start(result: &Result<Value, crate::lifecycle::LifecycleError>) -> String {
    match result {
        Ok(value) => value.to_string(),
        Err(error) => format!("error: {error}"),
    }
}

#[test]
#[serial_test::serial(env)]
fn r_a_repeat_start_of_a_live_contract_seat_answers_already_running() {
    let fixture = Fixture::contract_seat("live", false);
    let before = fixture.server.panes();
    let result = seat_start::start(&fixture.request(), false);
    let after = fixture.server.panes();
    let got = describe_start(&result);
    assert!(
        result.as_ref().is_ok_and(|value| value["ok"] == json!(true) && value["status"] == json!("already_running")),
        "start by name contract: a contract seat whose runtime shows its recorded generation running on the carrier \
         its row records is live, exactly like a verified legacy seat; its repeat start answers ok, \
         status already_running, and is never refused as unverified; got {got}"
    );
    assert_eq!(before, after, "start by name contract: a live seat's repeat start spawns and stops nothing; got {got}");
    assert_eq!(sample_process(&fixture.process), ProcessState::Alive, "the live carrier is untouched; got {got}");
}

#[test]
// Contract TUI input profiles are declared for macOS only; elsewhere the launch refuses with ProfileUnavailable.
#[cfg_attr(not(target_os = "macos"), ignore = "contract TUI input profiles are declared for macOS only")]
#[serial_test::serial(env)]
fn r_b_start_of_a_contract_seat_whose_window_is_gone_plans_its_recovery() {
    let fixture = Fixture::contract_seat("gone", false);
    fixture.kill_seat_window();
    let before = fixture.server.panes();
    // The dry run answers the plan of the real start without spawning a provider.
    let result = seat_start::start(&fixture.request(), true);
    let got = describe_start(&result);
    assert!(
        result.as_ref().is_ok_and(|value| value["ok"] == json!(true) && value["status"] == json!("planned")),
        "start by name contract: the provider process has exited -> status recovering (its dry run answers the \
         recovery as planned): the seat is stopped through the stop contract, then started again; it is never \
         refused as unverified because its killed carrier has exited; got {got}"
    );
    assert_eq!(before, fixture.server.panes(), "a dry run spawns and stops nothing; got {got}");
}

#[test]
#[serial_test::serial(env)]
fn r_c_publishing_a_contract_seat_records_its_carrier_in_both_rows() {
    let fixture = Fixture::contract_seat("carrier", false);
    // An earlier carrier's values still on the row: they must not survive the new publication.
    let (mut row, _) = fixture.rows();
    row["pane_pid"] = json!(4_000_000);
    row["pane_birth_identity"] = json!("macos:1:1");
    row["spawned_at"] = json!("2001-01-01T00:00:00Z");
    fixture.state(row);
    let published = super::commands::publish_at(&fixture.root, TEAM, &SeatId::new(SEAT).unwrap(), false);
    assert!(published.is_ok(), "the shared native publication path must succeed: {:?}", published.err());
    let expected_birth = process_birth_identity(fixture.pane.pid).unwrap();
    for (copy, row) in [("agents", fixture.rows().0), ("teams.<team>.agents", fixture.rows().1)] {
        let carrier = json!({"pane_pid":row["pane_pid"],"pane_birth_identity":row["pane_birth_identity"],"spawned_at":row["spawned_at"]});
        assert_eq!(
            (row["pane_pid"].as_u64(), row["pane_birth_identity"].as_str()),
            (Some(u64::from(fixture.pane.pid)), Some(expected_birth.as_str())),
            "carrier fence contract: every path that creates or adopts a carrier, contract seats included, records \
             that carrier's pane_pid and exact pane_birth_identity in the {copy} row, and no value of an earlier \
             carrier survives there; row carrier fields {carrier}"
        );
        let spawned = row["spawned_at"].as_str().and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok());
        assert!(
            spawned.is_some_and(|at| at.timestamp() > 1_000_000_000 && row["spawned_at"] != json!("2001-01-01T00:00:00Z")),
            "carrier fence contract: the {copy} row holds a spawned_at taken at this creation or adoption, not an \
             earlier carrier's; row carrier fields {carrier}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn g_a_contract_seat_whose_pane_owner_cannot_be_proven_is_refused_as_unverified() {
    let fixture = Fixture::contract_seat("foreign", true);
    let before = fixture.server.panes();
    let result = seat_start::start(&fixture.request(), false);
    let got = describe_start(&result);
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("agent ownership/liveness is unverified")),
        "start by name contract: ownership or liveness that cannot be proven (the live pane carries another owner \
         binding) is refused with `agent ownership/liveness is unverified: ...`; got {got}"
    );
    assert_eq!(before, fixture.server.panes(), "a refused start spawns and stops nothing; got {got}");
    assert_eq!(sample_process(&fixture.process), ProcessState::Alive, "a refused start never signals the carrier");
}

#[test]
#[serial_test::serial(env)]
fn g_a_repeat_start_of_a_live_legacy_seat_answers_already_running() {
    let fixture = Fixture::new("legacy", "claude", "---\nname: worker\nprovider: claude\nmodel: claude-haiku-5-5\n---\nWorker.\n");
    let birth = process_birth_identity(fixture.pane.pid).unwrap();
    fixture.state(json!({
        "agent_id": SEAT, "provider": "claude", "model": "claude-haiku-5-5", "status": "running",
        "pane_id": fixture.pane.pane, "pane_pid": fixture.pane.pid, "pane_birth_identity": birth,
        "spawned_at": chrono::Utc::now().to_rfc3339(), "window": SEAT,
    }));
    let before = fixture.server.panes();
    let result = seat_start::start(&fixture.request(), false);
    let got = describe_start(&result);
    assert!(
        result.as_ref().is_ok_and(|value| value["status"] == json!("already_running")),
        "start by name contract: a live legacy seat with a verified carrier answers already_running; got {got}"
    );
    assert_eq!(before, fixture.server.panes(), "a live seat's repeat start spawns nothing; got {got}");
}

#[test]
#[serial_test::serial(env)]
fn r_d_repeat_start_of_a_contract_seat_in_a_team_without_an_explicit_generation_answers_already_running() {
    let fixture = Fixture::contract_seat_in_team_without_generation("nogen-repeat");
    if let Err(error) = commit_and_publish(&fixture) {
        panic!("precondition: the seat's start commits and publishes (see the guard below); got {error}");
    }
    let before = fixture.server.panes();
    let result = seat_start::start(&fixture.request(), false);
    let got = describe_start(&result);
    assert!(
        result.as_ref().is_ok_and(|value| value["ok"] == json!(true) && value["status"] == json!("already_running")),
        "start by name contract: a live contract seat in a team whose state records no explicit generation (a \
         leader's launch team, such as current) answers its repeat start ok, status already_running; it is never \
         refused as unverified, nor by a session ownership mismatch; got {got}"
    );
    assert_eq!(before, fixture.server.panes(), "a live seat's repeat start spawns and stops nothing; got {got}");
    assert_eq!(sample_process(&fixture.process), ProcessState::Alive, "the live carrier is untouched; got {got}");
}

#[test]
#[serial_test::serial(env)]
fn g_a_contract_seat_started_into_a_team_without_an_explicit_generation_commits_and_republishes() {
    let fixture = Fixture::contract_seat_in_team_without_generation("nogen-commit");
    let committed = commit_and_publish(&fixture);
    assert!(
        committed.is_ok(),
        "first teammate and carrier fence contracts: a contract seat started into an existing team whose state \
         records no explicit generation (a leader's launch team, such as current) commits; recording its carrier \
         never moves the team's session owner generation, so its publication is never refused as a workspace \
         session ownership mismatch; got {}",
        committed.unwrap_err()
    );
    let republished = super::commands::publish_at(&fixture.root, TEAM, &SeatId::new(SEAT).unwrap(), false);
    assert!(
        republished.is_ok(),
        "carrier fence contract: a later publication of the same seat (a resume or a team restart) keeps the same \
         session owner generation and commits; got {:?}",
        republished.err()
    );
}

/// A process outside every pane tree whose argv names this workspace and team, as a stray
/// provider leaves it: re-parented to init, never signalled by a team stop. Killed on drop.
struct EscapedProcess(u32);

impl EscapedProcess {
    fn naming(workspace: &Path, team: &str) -> Self {
        let argv = format!(
            "claude --mcp-config {{\"mcpServers\":{{\"team_orchestrator\":{{\"command\":\"team-agent\",\"args\":[\"mcp-server\",\"--workspace\",\"{ws}\"],\"env\":{{\"TEAM_AGENT_WORKSPACE\":\"{ws}\",\"TEAM_AGENT_TEAM_ID\":\"{team}\"}}}}}}}} --model claude-haiku-5-5",
            ws = workspace.display()
        );
        let out = std::process::Command::new("/bin/bash")
            .args(["-c", "( exec -a \"$0\" /bin/sleep 120 </dev/null >/dev/null 2>&1 & echo $! )", &argv])
            .output()
            .expect("start the escaped process");
        let pid = String::from_utf8_lossy(&out.stdout).trim().parse().expect("escaped pid");
        Self(pid)
    }
}

impl Drop for EscapedProcess {
    fn drop(&mut self) {
        let _ = std::process::Command::new("/bin/kill").arg(self.0.to_string()).status();
    }
}

/// Issue #582. A team stop that fails only because of an escaped process still records a
/// contract seat whose native stop committed (its runtime holds it `Stopped`, its carrier
/// gone) as `stopped` in both row copies and lists it in `effects.worker_seats_stopped`, like
/// a legacy worker whose pane it confirmed killed. Here the seat's native stop committed in an
/// earlier unclean stop that left its row `running`; the repeated team stop answers it
/// `already_stopped`. A later start of that seat is never refused as unverified.
#[test]
// Contract TUI input profiles are declared for macOS only; elsewhere the launch refuses with ProfileUnavailable.
#[cfg_attr(not(target_os = "macos"), ignore = "contract TUI input profiles are declared for macOS only")]
#[serial_test::serial(env)]
fn r_e_a_contract_seat_whose_native_stop_committed_in_an_unclean_team_stop_is_recorded_stopped_and_starts_again() {
    let fixture = Fixture::contract_seat("unclean-stop", false);
    // The row as a contract publication records it: the seat's carrier PID and exact birth.
    let (mut row, _) = fixture.rows();
    row["pane_pid"] = json!(fixture.pane.pid);
    row["pane_birth_identity"] = json!(process_birth_identity(fixture.pane.pid).unwrap());
    fixture.state(row);
    let seat_id = SeatId::new(SEAT).unwrap();
    let mut store = ProjectionStore::open(&fixture.binding.transport_root, fixture.binding.scope.clone(), &fixture.binding.endpoint).unwrap();
    let mut seat = store.seat(&seat_id).unwrap().expect("fixture seat");
    seat.status = SeatStatus::Stopped;
    store.fixture_put_seat(&seat).unwrap();
    drop(store);
    fixture.kill_seat_window();
    let escaped = EscapedProcess::naming(&fixture.root, TEAM);
    let out = crate::cli::lifecycle_port::shutdown(&fixture.root, true, Some(TEAM)).expect("the team stop completes");

    let stopped_natively = out["native_receipts"].as_array().is_some_and(|receipts| receipts.iter()
        .any(|receipt| receipt["agent_id"] == json!(SEAT) && receipt["status"] == json!("already_stopped")));
    assert!(stopped_natively, "fixture: the seat's runtime holds it stopped; out={out}");
    let listed = out["residuals"]["processes"].as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["pid"] == json!(escaped.0)));
    assert!(listed && out["ok"] == json!(false), "fixture: the escaped process makes the stop unclean; out={out}");

    let (row, mirror) = fixture.rows();
    assert_eq!(
        (row["status"].clone(), mirror["status"].clone()),
        (json!("stopped"), json!("stopped")),
        "shutdown contract: an unclean stop records a native seat whose stop committed (carrier gone) as \
         stopped in both row copies; out={out}"
    );
    assert!(
        out["effects"]["worker_seats_stopped"].as_array().is_some_and(|ids| ids.iter().any(|id| id == SEAT)),
        "shutdown contract: that seat is listed in effects.worker_seats_stopped; out={out}"
    );

    let start = seat_start::start(&fixture.request(), true);
    let got = describe_start(&start);
    assert!(
        start.as_ref().is_ok_and(|value| value["ok"] == json!(true)) && !got.contains("unverified"),
        "start by name contract: a seat stopped and verified is started again (its dry run answers the plan), \
         never refused as unverified; got {got}"
    );
}
