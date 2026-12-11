//! A seat's pane whose native process has exited stays in its tmux server as a dead pane
//! (`remain-on-exit on`). tmux 3.8 prints `#{pane_pid}` only while the pane's pty is open, so the
//! pane-metadata query of such a pane carries an empty pid field (tmux 3.7c still prints the
//! exited process's pid). That frame is the seat's own dead pane, not unreadable metadata:
//! - the parser reads it as a dead pane whose pid tmux did not report;
//! - a stop whose native exited gracefully re-opens that pane and closes it;
//! - spawn recovery removes it and reports positive absence;
//! - a native that exits during spawn still fails with its exit status.
//!
//! A pid tmux did not report never matches a live process, a dead pane still fails the alive
//! requirement, and a live pane without a pid stays refused.
//!
//! `r_*` cases are RED before the fix; the `real_tmux` ones are RED when `CONTRACT_TMUX` is a
//! tmux 3.8 and green on tmux 3.7c. `g_*` cases are guards that stay green on both. The real-tmux
//! cases need `CONTRACT_TMUX` (an absolute tmux); their native program is a copy of this test
//! binary running its ignored `native_terminal_fixture` case, never a real provider.
#![cfg(unix)]
mod physical_support;
mod support;

use physical_support::ReportedPid;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use support::FakeIo;
use team_agent_contract::contract::{delivery::*, descriptor::*, plan::*, types::*};
use team_agent_contract::host::{
    clock::{Clock, RealClock},
    command::*,
    files::ScopedDirectory,
    process::*,
    tmux::*,
    transport::*,
    HostErrorKind,
};
use team_agent_contract::orchestration::{lifecycle::*, physical::*, store::*};
use team_agent_contract::runtime::delivery::{ControlDefinition, ControlInputMode, ControlKind};

const BINDING: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The query answer for a seat's dead pane on tmux 3.8: the pane-pid field (4th) is empty, the
/// pane-dead field (7th) is `1` and the dead status (8th) is `0`.
fn tmux38_dead() -> String {
    format!("$0\t@0\t%0\t\tteam-crew\tworker\t1\t0\t0\t\t{BINDING}\t120\t40\n")
}

/// The same pane as tmux 3.7c answers for it: the exited process's pid is still printed.
fn tmux37_dead() -> String {
    tmux38_dead().replace("%0\t\t", "%0\t48213\t")
}

/// The same pane while its process runs.
fn tmux37_live() -> String {
    tmux37_dead().replace("\tworker\t1\t0\t", "\tworker\t0\t\t")
}

fn both_spellings(frame: &str) -> [String; 2] {
    [frame.to_string(), frame.replace('\t', r"\t")]
}

#[test]
fn r_tmux38_dead_pane_without_pid_is_read_as_a_dead_pane_with_no_pid() {
    for frame in both_spellings(&tmux38_dead()) {
        let pane = parse_pane(frame.as_bytes(), PaneMetadataStage::Query).unwrap_or_else(|error| {
            panic!(
                "tmux >= 3.8 prints an empty #{{pane_pid}} for a dead pane (remain-on-exit on); this query frame is a \
                 dead pane whose pid tmux did not report, not a metadata failure: {error}"
            )
        });
        assert!(pane.dead, "pane-dead 1 is a dead pane: {pane:?}");
        assert_eq!(pane.exit_code, Some(0), "the dead status is kept: {pane:?}");
        assert_eq!(
            pane.address.pid.reported(),
            None,
            "a pid tmux did not report is carried as no pid (None), never as a number: {pane:?}"
        );
        assert_eq!(
            (
                pane.address.session.as_str(),
                pane.address.window.as_str(),
                pane.address.pane.as_str(),
                pane.address.session_name.as_str(),
                pane.address.window_name.as_str(),
            ),
            ("$0", "@0", "%0", "team-crew", "worker")
        );
        assert_eq!(pane.binding, BINDING);
        assert_eq!(pane.mode, PaneMode::Normal);
        assert_eq!((pane.columns, pane.rows), (120, 40));
    }
}

#[test]
fn g_tmux37_dead_and_live_frames_keep_their_pid() {
    for stage in [PaneMetadataStage::NewSession, PaneMetadataStage::Query] {
        for frame in both_spellings(&tmux37_dead()) {
            let pane = parse_pane(frame.as_bytes(), stage).unwrap();
            assert!(pane.dead);
            assert_eq!(pane.exit_code, Some(0));
            assert_eq!(pane.address.pid.reported(), Some(48213));
            assert_eq!(pane.binding, BINDING);
        }
        for frame in both_spellings(&tmux37_live()) {
            let pane = parse_pane(frame.as_bytes(), stage).unwrap();
            assert!(!pane.dead);
            assert_eq!(pane.exit_code, None);
            assert_eq!(pane.address.pid.reported(), Some(48213));
        }
    }
}

#[test]
fn g_live_pane_without_pid_stays_refused() {
    let live = tmux38_dead().replace("\tworker\t1\t0\t", "\tworker\t0\t\t");
    for stage in [PaneMetadataStage::NewSession, PaneMetadataStage::Query] {
        for frame in both_spellings(&live) {
            let error = parse_pane(frame.as_bytes(), stage).unwrap_err();
            assert_eq!(error.operation, "tmux pane pid", "{error}");
            assert_eq!(error.kind, HostErrorKind::Unknown, "{error}");
            let metadata = error.metadata.as_ref().unwrap();
            assert_eq!((metadata.stage, metadata.actual_fields), (stage, 13));
        }
    }
}

#[test]
fn g_dead_pane_with_an_invalid_pid_stays_refused() {
    for stage in [PaneMetadataStage::NewSession, PaneMetadataStage::Query] {
        for pid in ["0", "1", "-5", " ", "abc", "4294967296", "12 3"] {
            let dead = tmux38_dead().replace("%0\t\t", &format!("%0\t{pid}\t"));
            for frame in both_spellings(&dead) {
                let error = parse_pane(frame.as_bytes(), stage).unwrap_err();
                assert_eq!(error.operation, "tmux pane pid", "pid {pid:?}: {error}");
                assert_ne!(error.kind, HostErrorKind::PaneAbsent);
            }
        }
    }
}

#[test]
fn g_a_dead_flag_without_pid_does_not_excuse_other_fields() {
    let dead = tmux38_dead();
    for broken in [
        dead.replace("\tworker\t1\t0\t", "\tworker\t2\t0\t"),
        dead.replace("\tworker\t1\t0\t", "\tworker\t\t0\t"),
        dead.replace("$0\t", "\t"),
        dead.replace("\t@0\t", "\t\t"),
        dead.replace("\t%0\t", "\t\t"),
        dead.replace("\t120\t40", "\t0\t40"),
        dead.replace("\t120\t40", "\t120\t"),
        dead.replace("\t1\t0\t0\t", "\t1\tx\t0\t"),
        dead.replace("\t120\t40", "\t120"),
        format!("{dead}{dead}"),
    ] {
        for stage in [PaneMetadataStage::NewSession, PaneMetadataStage::Query] {
            let error = parse_pane(broken.as_bytes(), stage).unwrap_err();
            assert_ne!(error.kind, HostErrorKind::PaneAbsent, "{broken:?}: {error}");
        }
    }
}

#[test]
fn g_all_empty_query_frame_stays_pane_absent() {
    for frame in both_spellings(&format!("{}\n", "\t".repeat(12))) {
        let error = parse_pane(frame.as_bytes(), PaneMetadataStage::Query).unwrap_err();
        assert_eq!(error.kind, HostErrorKind::PaneAbsent, "{error}");
        assert_eq!(error.operation, "tmux pane absent");
        let error = parse_pane(frame.as_bytes(), PaneMetadataStage::NewSession).unwrap_err();
        assert_ne!(error.kind, HostErrorKind::PaneAbsent, "never at spawn: {error}");
    }
}

// ---- real tmux -------------------------------------------------------------------------------

#[test]
#[ignore = "internal owned TTY fixture; invoked only by the dead pane tests"]
fn native_terminal_fixture() {
    physical_support::native_terminal::run();
}

const GRACEFUL: &str = "graceful-exit";
static EXIT: [ControlDefinition; 1] = [ControlDefinition {
    profile_id: "physical-fixture",
    policy_sha256: physical_support::POLICY,
    operation: Operation::Stop,
    kind: ControlKind::Exit,
    command: "/fixture-exit",
    input_mode: ControlInputMode::DirectTyping,
}];

fn contract_tmux() -> PathBuf {
    let tmux = PathBuf::from(std::env::var_os("CONTRACT_TMUX").expect("prepared absolute tmux"));
    assert!(tmux.is_absolute(), "CONTRACT_TMUX must be absolute: {}", tmux.display());
    tmux
}

/// A fresh `/tmp/tac-*` root whose tmux servers are reaped when the returned guard drops.
fn owned_root(label: &str, tmux: &Path) -> (PathBuf, physical_support::OwnedTmuxRoot) {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let root = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("tac-{label}-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let guard = physical_support::OwnedTmuxRoot::new(&root, tmux);
    (root, guard)
}

fn limits() -> HostLimits {
    HostLimits {
        command_output: OutputLimits { stdout: 256 * 1024, stderr: 65536, stdin: 2 * 1024 * 1024 },
        max_script_bytes: 128 * 1024,
        max_capture_bytes: 256 * 1024,
        max_payload_bytes: 1024 * 1024,
        max_executable_bytes: 512 * 1024 * 1024,
        poll_interval: Duration::from_millis(10),
        columns: 120,
        rows: 40,
    }
}

fn request(identity: InstanceIdentity, launcher: LaunchEntrypoint, executable: PathBuf, cwd: &Path, runtime_root: &Path, native: NativeIdentity) -> LaunchRequest {
    LaunchRequest {
        provider: "physical-fixture".into(),
        operation: Operation::Fresh,
        mode: LaunchMode::FullWorker,
        auth: AuthMode::NativeSubscription,
        model: Some(GRACEFUL.into()),
        role_effort: None,
        team_effort: None,
        bypass: false,
        prompt: Some("dead pane fixture".into()),
        identity,
        native,
        paths: LaunchPaths {
            launcher,
            executable,
            candidate: std::env::current_exe().unwrap().canonicalize().unwrap(),
            cwd: resolve_cwd(cwd).unwrap(),
            runtime_root: runtime_root.to_path_buf(),
        },
        channel: Channel::Tmux,
        input_profile: Some("physical-fixture".into()),
        evidence_kind: EvidenceKind::Fixture,
        preassigned_session: None,
        resume: None,
        fork: None,
    }
}

/// A public `fixture` command that exits with status 3 instead of executing the native.
fn launcher_that_exits_with_status_3(image: &Path) -> LaunchEntrypoint {
    use std::os::unix::fs::PermissionsExt;
    let bin = image.parent().unwrap().join("exiting-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let entry = bin.join("fixture");
    let script = "#!/bin/sh\nsleep 0.3\nexit 3\n";
    std::fs::write(&entry, script).unwrap();
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
    LaunchEntrypoint {
        command: "fixture".into(),
        search_path: std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        executable: entry,
        sha256: team_agent_contract::host::digest(script.as_bytes()),
    }
}

fn raw(tmux: &Path, endpoint: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tmux).arg("-S").arg(endpoint).args(args).env_remove("TMUX").env_remove("TMUX_PANE").output().unwrap()
}

fn panes(tmux: &Path, endpoint: &Path) -> String {
    let out = raw(tmux, endpoint, &["list-panes", "-a", "-F", "#{pane_id} dead=#{pane_dead} status=#{pane_dead_status} pid=[#{pane_pid}]"]);
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)).trim().to_string()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One seat spawned by the contract host on its own private tmux server.
struct HostSeat {
    tmux: PathBuf,
    spawn: SpawnReceipt,
    observation: Option<SpawnObservation>,
    _root: physical_support::OwnedTmuxRoot,
}

fn host_seat(label: &str, exits_at_start: bool) -> HostSeat {
    let tmux = contract_tmux();
    let (root, guard) = owned_root(label, &tmux);
    let mut identity = physical_support::owner();
    identity.instance = InstanceId::new(format!("dead-pane-{label}")).unwrap();
    let directory = ScopedDirectory::create(&root.join("d"), identity.clone()).unwrap();
    let cwd = directory.path().join("work");
    std::fs::create_dir(&cwd).unwrap();
    let (executable, hash) = physical_support::native_terminal::copy_executable(directory.path());
    let launcher = if exits_at_start {
        launcher_that_exits_with_status_3(&executable)
    } else {
        physical_support::public_launcher(&executable, hash)
    };
    let native = physical_support::native(hash);
    let d = physical_support::descriptor(GRACEFUL, &native);
    let h = physical_support::native_terminal::hooks();
    let launch = resolve_launch(&d, &h, &request(identity, launcher, executable, &cwd, directory.path(), native), None).unwrap();
    let plan = team_agent_contract::contract::hooks::PlanHook::plan(&physical_support::native_terminal::PLAN, &launch).unwrap();
    let clock = RealClock::new();
    let mut host = TmuxHost::new(directory, tmux.clone(), limits(), RealCommandRunner::default()).unwrap();
    let mut observation = None;
    let spawn = host.spawn_owned_observed(&d, &launch, &plan, &MaterializeReceipt { resources: vec![] },
        &clock, clock.now() + Duration::from_secs(20), &mut |seen| { observation = Some(seen.clone()); Ok(()) });
    HostSeat { tmux, spawn, observation, _root: guard }
}

impl HostSeat {
    fn target(&self) -> TargetReceipt {
        self.spawn.target.clone().unwrap_or_else(|| panic!("the fixture seat spawned: {:?}", self.spawn))
    }

    /// Type the fixture's exit command into the ready composer, as a user would, and wait until
    /// the native has exited and its pane is left dead. Returns the pane listing at that point.
    fn exit_gracefully(&self) -> String {
        let target = self.target();
        wait_for("the fixture composer", || {
            let out = raw(&self.tmux, &target.endpoint, &["capture-pane", "-p", "-t", &target.pane]);
            String::from_utf8_lossy(&out.stdout).contains("READY|-")
        });
        assert!(raw(&self.tmux, &target.endpoint, &["send-keys", "-t", &target.pane, "-l", "/fixture-exit"]).status.success());
        assert!(raw(&self.tmux, &target.endpoint, &["send-keys", "-t", &target.pane, "Enter"]).status.success());
        wait_for("the native to exit", || sample_process(&target.process) == ProcessState::Exited);
        let dead = format!("{} dead=1 status=0 ", target.pane);
        wait_for("the dead pane", || panes(&self.tmux, &target.endpoint).lines().any(|line| line.starts_with(&dead)));
        let listing = panes(&self.tmux, &target.endpoint);
        let version = Command::new(&self.tmux).arg("-V").output().unwrap().stdout;
        println!("DEAD_PANE_LISTING {} :: {listing}", String::from_utf8_lossy(&version).trim());
        listing
    }
}

/// A process stamp of a process that is certainly alive: this test process.
fn live_process() -> (u32, String, u32) {
    let pid = std::process::id();
    (pid, process_birth_identity(pid).unwrap(), std::os::unix::process::parent_id())
}

#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); the contract CI jobs set it and run with --include-ignored --skip native_terminal_fixture"]
fn r_real_tmux_stop_after_a_graceful_native_exit_closes_the_dead_pane() {
    let tmux = contract_tmux();
    let (parent, _guard) = owned_root("gs", &tmux);
    let root = parent.join("owned");
    let mut store = ContractStore::create(&root, ScopeId::new("scope").unwrap(), "fixture-coordinator").unwrap();
    let cwd = root.join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    let (executable, hash) = physical_support::native_terminal::copy_executable(&root);
    let native = physical_support::native(hash);
    let mut d = physical_support::descriptor(GRACEFUL, &native);
    d.session.fresh = FreshSession::NotApplicable;
    let h = physical_support::native_terminal::hooks();
    let clock = RealClock::new();
    let settings = || PhysicalSettings {
        tmux: tmux.clone(),
        limits: limits(),
        action_budget: Duration::from_secs(20),
        freshness: Duration::from_secs(2),
        journal_bytes: 2 * 1024 * 1024,
    };
    let identity = InstanceIdentity {
        scope: ScopeId::new("scope").unwrap(),
        seat: SeatId::new("worker").unwrap(),
        instance: InstanceId::new("graceful-worker-1").unwrap(),
        generation: Generation(1),
    };
    let events = root.join(physical_support::native_terminal::event_log_name(&identity));
    let launcher = physical_support::public_launcher(&executable, hash);
    let request = request(identity, launcher, executable, &cwd, &root, native);
    let start = OperationId::new("graceful-start").unwrap();
    let mut runtime = PhysicalRuntime::new(
        Registration { descriptor: &d, hooks: &h, controls: &EXIT, startup: None, session_panel: None },
        settings(), start.clone(), &clock,
    ).unwrap();
    let mut io = FakeIo::new("unused");
    let started = Lifecycle { store: &mut store, host: &mut runtime, io: &mut io }
        .startup(
            &Adapter { descriptor: &d, hooks: &h, catalog: None },
            &request,
            Routing { pane: "unspawned-worker".into(), binding_key: "unbound-worker".into(), server_key: "fixture-server".into() },
            start,
        )
        .unwrap();
    assert_eq!(started.outcome, Outcome::Committed, "{started:?}");
    let seat = started.target;
    let target = seat.physical.clone().unwrap();
    let tmux_hash = fingerprint_file(&tmux, 512 * 1024 * 1024, Duration::from_secs(5)).unwrap();
    let server = capture_process(target.process.parent, &tmux, tmux_hash, Duration::from_secs(5)).unwrap();

    // The stop waits for the ready composer, types the registered exit command, observes the
    // native exit, then re-opens the seat's pane, which its server keeps as a dead pane.
    let mut stopper = PhysicalRuntime::new(
        Registration { descriptor: &d, hooks: &h, controls: &EXIT, startup: None, session_panel: None },
        settings(), OperationId::new("graceful-stop").unwrap(), &clock,
    ).unwrap();
    stopper.evidence.push(physical_support::capability(&target, Operation::Stop));
    let stopped = Lifecycle { store: &mut store, host: &mut stopper, io: &mut io }
        .teardown(&seat.identity, OperationId::new("graceful-stop").unwrap())
        .unwrap_or_else(|error| panic!("graceful native stop: {error:?}"));
    let log = std::fs::read_to_string(&events).unwrap_or_default();
    assert!(
        log.lines().any(|line| line.contains("\"graceful_exit\"")),
        "the stop typed the registered exit command and the native exited by itself; events: {log}"
    );
    assert_eq!(
        stopped.outcome,
        Outcome::Committed,
        "a stop whose native exited gracefully closes the seat's own dead pane (remain-on-exit on), also when tmux \
         (>= 3.8) reports no #{{pane_pid}} for it: phase={:?} failure={:?} recovery_failure={:?}",
        stopped.phase, stopped.failure, stopped.recovery_failure
    );
    assert_eq!(sample_process(&target.process), ProcessState::Exited);
    assert_eq!(std::fs::symlink_metadata(&target.endpoint).unwrap_err().kind(), std::io::ErrorKind::NotFound,
        "the private socket is removed after the close");
    wait_for("the private tmux server to exit", || sample_process(&server) == ProcessState::Exited);
}

#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); the contract CI jobs set it and run with --include-ignored --skip native_terminal_fixture"]
fn r_real_tmux_dead_pane_without_pid_is_restored_and_closed() {
    let seat = host_seat("rc", false);
    let target = seat.target();
    let listing = seat.exit_gracefully();
    let clock = RealClock::new();
    let mut host = TmuxHost::restore_owned(target.clone(), seat.tmux.clone(), limits(), RealCommandRunner::default(),
        &clock, clock.now() + Duration::from_secs(5))
        .unwrap_or_else(|error| panic!(
            "restore (alive requirement off) re-opens the seat's own dead pane after its native exited, also when \
             tmux reports no pid for it: {error}; panes: {listing}"
        ));
    let close = host.close_owned_pane(&target, &clock, clock.now() + Duration::from_secs(5));
    assert_eq!(close.pane_close.outcome, StepOutcome::Confirmed, "{close:?}; panes: {listing}");
    assert_eq!(close.native, ProcessState::Exited, "{close:?}");
    assert_eq!(close.socket_cleanup.outcome, StepOutcome::Confirmed, "{close:?}");
    assert_eq!(std::fs::symlink_metadata(&target.endpoint).unwrap_err().kind(), std::io::ErrorKind::NotFound);
}

#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); the contract CI jobs set it and run with --include-ignored --skip native_terminal_fixture"]
fn r_real_tmux_spawn_recovery_removes_a_dead_pane_without_pid() {
    let seat = host_seat("rv", false);
    let target = seat.target();
    let observation = seat.observation.clone().unwrap();
    let listing = seat.exit_gracefully();
    // A sibling window keeps the private server running once recovery removes the dead pane, so
    // the pane's absence is read from the server's pane inventory.
    assert!(raw(&seat.tmux, &target.endpoint, &["new-window", "-d", "-t", &target.session, "-n", "sibling", "exec sleep 100"]).status.success());
    let clock = RealClock::new();
    let recovered = TmuxHost::recover_spawn(&observation, seat.tmux.clone(), limits(), RealCommandRunner::default(),
        &clock, clock.now() + Duration::from_secs(5));
    assert!(
        matches!(recovered, Ok(None)),
        "spawn recovery of a pane whose native exited removes the dead pane and reports positive absence, also \
         when tmux reports no pid for it: {recovered:?}; panes: {listing}"
    );
    let after = panes(&seat.tmux, &target.endpoint);
    assert!(!after.lines().any(|line| line.starts_with(&format!("{} ", target.pane))), "dead pane removed: {after}");
    assert_eq!(after.lines().count(), 1, "the sibling pane is untouched: {after}");
}

#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); the contract CI jobs set it and run with --include-ignored --skip native_terminal_fixture"]
fn last_dead_private_pane_recovers_when_its_server_exits() {
    let seat = host_seat("last", false);
    let target = seat.target();
    let observation = seat.observation.as_ref().unwrap();
    let listing = seat.exit_gracefully();
    let clock = RealClock::new();
    for attempt in 1..=2 {
        let recovered = TmuxHost::recover_spawn(observation, seat.tmux.clone(), limits(),
            RealCommandRunner::default(), &clock, clock.now() + Duration::from_secs(5));
        assert!(matches!(recovered, Ok(None)), "attempt={attempt} panes={listing} result={recovered:?}");
    }
    assert!(!target.endpoint.exists(), "the verified dead private endpoint is reusable");
}

#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); the contract CI jobs set it and run with --include-ignored --skip native_terminal_fixture"]
fn r_real_tmux_native_that_exits_during_spawn_reports_its_exit_status() {
    let seat = host_seat("sx", true);
    let spawn = &seat.spawn;
    assert!(spawn.target.is_none(), "{spawn:?}");
    assert!(spawn.may_have_spawned, "{spawn:?}");
    assert_eq!(
        spawn.problem.as_ref().map(|problem| problem.operation),
        Some("native exited during spawn"),
        "a pane that dies during spawn fails as a native exit with its status, also when tmux reports no pid for \
         the dead pane: {spawn:?}"
    );
    assert_eq!(spawn.observed_exit_code, Some(3), "{spawn:?}");
}

#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); the contract CI jobs set it and run with --include-ignored --skip native_terminal_fixture"]
fn g_real_tmux_dead_pane_never_matches_a_live_process_or_the_alive_requirement() {
    let seat = host_seat("gl", false);
    let target = seat.target();
    let observation = seat.observation.clone().unwrap();
    let listing = seat.exit_gracefully();
    let clock = RealClock::new();
    let deadline = || clock.now() + Duration::from_secs(5);

    let preflight = TmuxHost::preflight_stop(&target, seat.tmux.clone(), limits(), RealCommandRunner::default(), &clock, deadline());
    assert!(preflight.is_err(), "the alive requirement refuses a dead pane: {listing}");

    // Records whose process is a live process (this test): the dead pane is never theirs.
    let (pid, birth, parent) = live_process();
    let mut forged = target.clone();
    forged.process.identity.pid = pid;
    forged.process.identity.birth_identity = birth.clone();
    forged.process.parent = parent;
    assert_eq!(sample_process(&forged.process), ProcessState::Alive);
    let restored = TmuxHost::restore_owned(forged, seat.tmux.clone(), limits(), RealCommandRunner::default(), &clock, deadline());
    assert!(restored.is_err(), "a dead pane never matches a live recorded process: {:?}; panes: {listing}", restored.err());
    let mut forged = observation.clone();
    forged.pane_pid = pid;
    forged.birth_identity = Some(birth);
    let recovered = TmuxHost::recover_spawn(&forged, seat.tmux.clone(), limits(), RealCommandRunner::default(), &clock, deadline());
    assert!(recovered.is_err(), "spawn recovery never adopts or removes a dead pane for a live process: {recovered:?}; panes: {listing}");

    let after = panes(&seat.tmux, &target.endpoint);
    assert!(after.lines().any(|line| line.starts_with(&format!("{} dead=1 ", target.pane))), "refusals leave the dead pane: {after}");
}
