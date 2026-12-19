//! A team restart that keeps conversations (`team restart --session preserve`, which reaches the
//! restart handler with fresh starts not allowed) must never answer `restart_mode: fresh` for a
//! contract seat that has history. It resumes that seat's own native session, or the whole restart
//! is refused before any stop: `ok: false`, a `refused_*` status naming `no_persisted_session_id`
//! for the seat, and every seat's generation, pane and process unchanged.
//!
//! Fixture: one contract seat (`codex` role → `codex_tui` leaf) with a durable framework binding
//! and a committed native seat in its own store, a live carrier process, and no bound native
//! session. `codex` is a local wrapper that only answers its version and model catalog. `tmux` is a
//! recording wrapper, so any stop or spawn the restart attempts is visible as a recorded call.
//! Nothing here starts a real provider or a real tmux server.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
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

const TEAM: &str = "keep";
const SEAT: &str = "worker";
const FIRST_SEND_AT: &str = "2026-12-01T10:00:00Z";

struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
impl RestoreEnv {
    fn capture() -> Self {
        Self(["TMPDIR", "HOME", "PATH", "TMUX", "TMUX_PANE"].into_iter().map(|key| (key, std::env::var_os(key))).collect())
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

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: PathBuf,
    cwd: CwdIdentity,
    binding: Binding,
    team_dir: PathBuf,
    wrappers: PathBuf,
    seat: SeatRecord,
    _carrier: ChildGuard,
    _listener: UnixListener,
    _env: RestoreEnv,
    // Last field: released only after the environment is restored.
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Seat history as the restart contract defines it for every seat kind.
#[derive(Clone, Copy, PartialEq)]
enum History {
    /// A business message was delivered and a result reported.
    Worked,
    /// The seat never did any work.
    None,
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

impl Fixture {
    fn new(label: &str, history: History) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // PATH, HOME and TMPDIR are process-wide: one fixture at a time.
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let one_at_a_time = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let env = RestoreEnv::capture();
        std::env::remove_var("TMUX");
        std::env::remove_var("TMUX_PANE");
        std::env::set_var("TMPDIR", "/tmp");
        let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = Path::new("/tmp").canonicalize().unwrap();
        let root = tmp.join(format!("ta-crp-{label}-{}-{serial}", std::process::id()));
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
        // Records every tmux call; answers only a server listing and an empty pane probe.
        write_executable(
            &wrappers.join("tmux"),
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/tmux-calls\"\ncase \"$*\" in\n *list-sessions*) exit 0;;\n *display-message*) printf '\\t\\t\\t\\t\\t\\t\\t\\t\\t\\t\\t\\t\\n'; exit 0;;\n *) exit 92;;\nesac\n",
        );
        let executable = PathBuf::from("/bin/sleep").canonicalize().unwrap();
        std::os::unix::fs::symlink(&executable, engines.join("codex")).unwrap();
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
        let binding = Binding {
            version: 1,
            workspace: cwd.clone(),
            team: TEAM.into(),
            scope: scope.clone(),
            endpoint: format!("framework:{}", scope.as_str()),
            candidate_sha256: fingerprint_file(&candidate, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap(),
            candidate,
            tmux: wrappers.join("tmux"),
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

        let engine_sha = fingerprint_file(&executable, 1024 * 1024 * 1024, Duration::from_secs(10)).unwrap();
        let native = NativeIdentity {
            version: "codex-cli 0.167.2".into(),
            harness: "codex".into(),
            ui: "tui".into(),
            platform: if cfg!(target_os = "macos") { Platform::MacOs } else { Platform::Linux },
            executable_sha256: engine_sha,
        };
        let carrier = ChildGuard(
            std::process::Command::new(&executable).arg("300").current_dir(&root).spawn().unwrap(),
        );
        let process = capture_process(carrier.0.id(), &executable, engine_sha, Duration::from_secs(5)).unwrap();

        let socket = root.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let socket_meta = std::fs::symlink_metadata(&socket).unwrap();
        let identity = InstanceIdentity {
            scope: scope.clone(),
            seat: SeatId::new(SEAT).unwrap(),
            instance: InstanceId::new("instance-first").unwrap(),
            generation: Generation(1),
        };
        let directory = ScopedDirectory::create(&root.join("native"), identity.clone()).unwrap();
        let owner = directory.receipt();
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
            format!("shared-v1:{signature}:{}:{}:false:{}", socket_meta.dev(), socket_meta.ino(), socket.display())
                .as_bytes(),
        ));
        let provider = ProviderId::new("codex_tui").unwrap();
        let seat = SeatRecord {
            identity: identity.clone(),
            provider: provider.clone(),
            native: native.clone(),
            cwd: cwd.clone(),
            endpoint: socket.to_string_lossy().into_owned(),
            pane: "%1".into(),
            binding_key: binding_key.clone(),
            profile: "fixture".into(),
            server_key: "fixture".into(),
            evidence_kind: EvidenceKind::Native,
            // A live contract start commits its seat as Starting and leaves it there.
            status: SeatStatus::Starting,
            process: Some(process.identity.clone()),
            physical: Some(TargetReceipt {
                directory: owner.clone(),
                endpoint: socket.clone(),
                socket_device: socket_meta.dev(),
                socket_inode: socket_meta.ino(),
                shared_endpoint: true,
                created_session: false,
                session: "$1".into(),
                window: "@1".into(),
                pane: "%1".into(),
                columns: 120,
                rows: 40,
                binding: binding_key,
                process,
                provider,
                cwd: cwd.clone(),
                native,
                evidence_kind: EvidenceKind::Native,
                candidate_sha256: binding.candidate_sha256,
                native_session: None,
            }),
            // No bound native session: the startup observation was deferred.
            session: None,
            resources: vec![],
            workspace_resources: vec![],
            bootstrap_used: history == History::Worked,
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

        let mut row = json!({
            "provider": "codex_tui", "contract_provider": "codex_tui", "runtime_family": "contract",
            "status": "running", "contract_scope": scope.as_str(), "contract_instance": "instance-first",
            "generation": 1, "native_endpoint": socket, "native_pane": "%1", "pane_id": "%1",
            "model": "first-model", "owner_team_id": TEAM, "team_key": TEAM, "session_id": null,
        });
        if history == History::Worked {
            row["first_send_at"] = json!(FIRST_SEND_AT);
            row["last_result_at"] = json!(FIRST_SEND_AT);
            row["task_prompt_delivered"] = json!(true);
        }
        let team = json!({"team_key": TEAM, "active_team_key": TEAM, "team_dir": team_dir, "workspace": root,
            "status": "alive", "session_name": format!("team-crp-{TEAM}"), "agents": {SEAT: row}});
        let mut file = team.clone();
        file["teams"] = json!({ TEAM: team });
        let runtime = root.join(".team").join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("state.json"), serde_json::to_vec_pretty(&file).unwrap()).unwrap();

        Self {
            root,
            cwd,
            binding,
            team_dir,
            wrappers,
            seat,
            _carrier: carrier,
            _listener: listener,
            _env: env,
            _serial: one_at_a_time,
        }
    }

    /// The handler `team restart` reaches: `--session preserve` passes no fresh permission.
    fn restart(&self, allow_fresh: bool) -> Value {
        match team_agent::cli::lifecycle_port::restart(&self.cwd.path, allow_fresh, Some(TEAM), None) {
            Ok(value) => value,
            Err(error) => json!({"handler_error": error.to_string()}),
        }
    }

    fn tmux_calls(&self) -> String {
        std::fs::read_to_string(self.wrappers.join("tmux-calls")).unwrap_or_default()
    }

    fn current_seat(&self) -> Option<SeatRecord> {
        let store =
            ProjectionStore::open(&self.binding.transport_root, self.binding.scope.clone(), &self.binding.endpoint)
                .unwrap();
        store.seat(&self.seat.identity.seat).unwrap()
    }

    fn evidence(&self, receipt: &Value) -> String {
        format!(
            "receipt={receipt}\nseat after={:?}\ntmux calls:\n{}\nteam dir={}",
            self.current_seat().map(|seat| (seat.identity, seat.status, seat.process, seat.session)),
            self.tmux_calls(),
            self.team_dir.display()
        )
    }
}

/// tmux verbs that stop, spawn or type. Listing, probing and capturing a pane are not effects.
const TERMINAL_EFFECTS: &[&str] = &[
    "kill-", "new-session", "new-window", "split-window", "respawn", "send-keys", "paste-buffer", "load-buffer",
];

fn carrier_alive(pid: u32) -> bool {
    pid != 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

fn refused_for_missing_session(receipt: &Value) -> bool {
    let refused = receipt["ok"] == json!(false)
        && (receipt["status"].as_str().is_some_and(|status| status.starts_with("refused_"))
            || receipt["status_class"] == json!("refused_resume_atomicity"));
    let named = receipt["unresumable"].as_array().is_some_and(|entries| {
        entries.iter().any(|entry| entry["agent_id"] == json!(SEAT) && entry["reason"] == json!("no_persisted_session_id"))
    }) || receipt["status"] == json!("refused_no_session_id");
    refused && named
}

fn answered_fresh(receipt: &Value) -> bool {
    receipt["agents"]
        .as_array()
        .is_some_and(|agents| agents.iter().any(|agent| agent["agent_id"] == json!(SEAT) && agent["restart_mode"] == json!("fresh")))
}

#[test]
// Contract TUI input profiles are declared for macOS only; elsewhere the launch refuses with ProfileUnavailable.
#[cfg_attr(not(target_os = "macos"), ignore = "contract TUI input profiles are declared for macOS only")]
#[serial_test::serial(env)]
fn r_preserve_restart_of_a_contract_seat_with_history_and_no_bound_session_refuses_before_any_stop() {
    let fixture = Fixture::new("r1", History::Worked);
    let before = fixture.current_seat().expect("fixture seat");
    let receipt = fixture.restart(false);
    let evidence = fixture.evidence(&receipt);
    assert!(
        !answered_fresh(&receipt),
        "restart contract: a contract seat with history is never answered restart_mode fresh under --session preserve\n{evidence}"
    );
    assert!(
        refused_for_missing_session(&receipt),
        "restart contract: a contract seat with history and no bound native session must make --session preserve \
         refuse the whole restart (ok false, refused_* status, unresumable entry with reason no_persisted_session_id)\n{evidence}"
    );
    let calls = fixture.tmux_calls();
    let effects: Vec<&str> = calls
        .lines()
        .filter(|call| TERMINAL_EFFECTS.iter().any(|effect| call.contains(effect)))
        .collect();
    assert!(
        effects.is_empty(),
        "restart contract: the preserve refusal is decided before any stop or spawn, and nothing is typed into a \
         composer that is not ready; terminal effects attempted: {effects:?}\n{evidence}"
    );
    assert!(
        carrier_alive(before.process.as_ref().map_or(0, |process| process.pid)),
        "restart contract: a refused preserve restart leaves the seat's process running\n{evidence}"
    );
    let after = fixture.current_seat().expect("seat after refusal");
    assert_eq!(
        (&after.identity, after.status, &after.process),
        (&before.identity, before.status, &before.process),
        "restart contract: a refused preserve restart leaves the seat's generation, instance and process unchanged\n{evidence}"
    );
}

#[test]
#[serial_test::serial(env)]
fn g_preserve_restart_of_a_contract_seat_without_history_is_not_refused_for_a_missing_session() {
    let fixture = Fixture::new("g1", History::None);
    let receipt = fixture.restart(false);
    assert!(
        !refused_for_missing_session(&receipt),
        "restart contract: a seat that never did any work may start fresh unasked; preserve must not refuse it \
         for a missing session\n{}",
        fixture.evidence(&receipt)
    );
}

#[test]
#[serial_test::serial(env)]
fn g_restart_that_allows_fresh_starts_never_refuses_a_contract_seat_for_a_missing_session() {
    let fixture = Fixture::new("g2", History::Worked);
    let receipt = fixture.restart(true);
    assert!(
        !refused_for_missing_session(&receipt),
        "restart contract: allowing fresh starts turns the missing-session refusal into a fresh start\n{}",
        fixture.evidence(&receipt)
    );
}
