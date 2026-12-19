#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::hermetic as hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};
use serial_test::serial;
use team_agent::coordinator::{
    coordinator_pid_path, write_coordinator_metadata, MetadataSource, Pid, WorkspacePath,
};
use team_agent::event_log::EventLog;
use team_agent::lifecycle::{restart_with_transport, RestartReport, ResumeDecision};
use team_agent::state::persist::{load_runtime_state, save_runtime_state};
use team_agent::transport::{ BackendKind, CaptureRange, CapturedText, InjectStage, Key, PaneField, PaneId, PaneInfo, PaneLiveness, SessionName, SpawnResult, Target, Transport, TransportError, WindowName };

#[test]
#[serial(env)]
fn restart_repairs_missing_resume_session_from_events_before_resume_decision() {
    let _caller = hermetic_guard::HermeticTestEnv::enter("resume-repair");
    let fixture = ResumeFixture::new("event-repair-success");
    fixture.seed_missing_session_state();
    let rollout = fixture.root.join("rollouts").join("worker-a.jsonl");
    std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    std::fs::write(&rollout, "{}\n").unwrap();
    EventLog::new(&fixture.team)
        .write(
            "session.captured",
            json!({
                "agent_id": "worker_a",
                "provider": "copilot",
                "session_id": "sess-from-events",
                "rollout_path": rollout.to_string_lossy().to_string(),
                "attribution_confidence": "high"
            }),
        )
        .unwrap();
    let _env = fixture.bounded_provider_home_env(&["sess-from-events"]);
    let transport = ResumeTransport::new(&fixture.team);

    let report = restart_with_transport(&fixture.team, false, None, &transport)
        .expect("restart should repair missing session from events and continue to resume");

    let state = load_runtime_state(&fixture.team).unwrap();
    let agent = state
        .pointer("/agents/worker_a")
        .unwrap_or_else(|| panic!("worker_a missing; state={state}"));
    assert_eq!(
        agent.get("session_id").and_then(Value::as_str),
        Some("sess-from-events"),
        "restart must restore session_id from the newest valid session.captured event before classification; state={state}"
    );
    assert_eq!(
        agent.get("captured_via").and_then(Value::as_str),
        Some("event_log_repair"),
        "event-log repair must mark captured_via=event_log_repair for auditability; state={state}"
    );
    assert_eq!(
        agent.get("attribution_confidence").and_then(Value::as_str),
        Some("high"),
        "event-log repair must preserve attribution confidence; state={state}"
    );
    assert!(
        matches!(
            report,
            RestartReport::Restarted { ref agents, .. }
                if agents.iter().any(|decision| {
                    decision.agent_id.as_str() == "worker_a"
                        && decision.decision == ResumeDecision::Resume
                        && decision.session_id.as_ref().is_some_and(|id| id.as_str() == "sess-from-events")
                })
        ),
        "restart must choose resume after event-log repair, not fresh/refuse; report={report:?} state={state}"
    );
}

#[test]
#[serial(env)]
fn restart_does_not_resurrect_tombstoned_event_session_and_refuses_without_allow_fresh() {
    let fixture = ResumeFixture::new("event-repair-tombstone");
    fixture.seed_missing_session_state();
    let rollout = fixture
        .root
        .join("rollouts")
        .join("worker-a-tombstoned.jsonl");
    std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    std::fs::write(&rollout, "{}\n").unwrap();
    EventLog::new(&fixture.team)
        .write(
            "session.captured",
            json!({
                "agent_id": "worker_a",
                "provider": "copilot",
                "session_id": "sess-tombstoned",
                "rollout_path": rollout.to_string_lossy().to_string(),
                "attribution_confidence": "high"
            }),
        )
        .unwrap();
    EventLog::new(&fixture.team)
        .write(
            "discard.session_tombstone",
            json!({ "agent_id": "worker_a", "session_id": "sess-tombstoned" }),
        )
        .unwrap();
    // The tombstoned session still has copilot backing: only the tombstone may block it.
    let _env = fixture.bounded_provider_home_env(&["sess-tombstoned"]);
    let transport = ResumeTransport::new(&fixture.team);

    let report = restart_with_transport(&fixture.team, false, None, &transport)
        .expect("tombstoned event recovery should produce an honest typed refusal, not an error");
    let state = load_runtime_state(&fixture.team).unwrap();

    assert!(
        matches!(report, RestartReport::RefusedResumeNotReady { .. }),
        "a newer discard.session_tombstone must block event-log resurrection; with the capture still \
         incomplete and fresh starts not allowed, restart answers resume_not_ready (the shipped report, \
         not a remapped atomicity refusal); report={report:?} state={state}"
    );
    assert!(
        state
            .pointer("/agents/worker_a/session_id")
            .and_then(Value::as_str)
            .is_none(),
        "tombstoned session must not be restored into state; state={state}"
    );
}

struct ResumeFixture {
    root: PathBuf,
    team: PathBuf,
}

impl ResumeFixture {
    fn new(tag: &str) -> Self {
        let root = tmp_dir(tag);
        let team = root.join("team");
        std::fs::create_dir_all(team.join("agents")).unwrap();
        std::fs::write(
            team.join("TEAM.md"),
            "---\nname: resumeteam\nobjective: Resume recovery contract.\nprovider: codex\n---\n\nTeam.\n",
        )
        .unwrap();
        std::fs::write(
            team.join("agents").join("worker_a.md"),
            "---\nname: worker_a\nrole: Worker A\nprovider: copilot\nmodel: gpt-5\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nWorker.\n",
        )
        .unwrap();
        let spec = team_agent::compiler::compile_team(&team).unwrap();
        std::fs::write(
            team.join("team.spec.yaml"),
            team_agent::model::yaml::dumps(&spec),
        )
        .unwrap();
        Self { root, team }
    }

    fn seed_missing_session_state(&self) {
        save_runtime_state(
            &self.team,
            &json!({
                "team_key": "resumeteam",
                "active_team_key": "resumeteam",
                "team_dir": self.team.to_string_lossy().to_string(),
                "spec_path": self.team.join("team.spec.yaml").to_string_lossy().to_string(),
                "session_name": "team-resumeteam",
                "agents": {
                    "worker_a": {
                        "status": "running",
                        "provider": "copilot",
                        "auth_mode": "subscription",
                        "role": "Worker A",
                        "tools": ["mcp_team"],
                        "window": "worker_a",
                        "pane_id": "%1",
                        "pane_pid": 4242,
                        "spawn_cwd": self.team.to_string_lossy().to_string(),
                        "spawned_at": "2026-06-09T00:00:00+00:00",
                        "first_send_at": "2026-06-09T00:01:00+00:00"
                    }
                }
            }),
        )
        .unwrap();
        self.seed_healthy_coordinator();
    }

    fn seed_healthy_coordinator(&self) {
        let workspace = WorkspacePath::new(self.team.clone());
        std::fs::create_dir_all(team_agent::model::paths::runtime_dir(workspace.as_path()))
            .unwrap();
        // M4: no SQLite message store fixture (MessageStore::open is retired).
        let pid = Pid::new(std::process::id());
        write_coordinator_metadata(&workspace, pid, MetadataSource::Boot).unwrap();
        std::fs::write(coordinator_pid_path(&workspace), pid.to_string()).unwrap();
    }

    /// Bounded capture deadlines plus a fixture HOME whose only provider
    /// state is the copilot resume backing (`sessions` rows in
    /// `~/.copilot/session-store.db`) for `copilot_sessions`.
    fn bounded_provider_home_env(&self, copilot_sessions: &[&str]) -> EnvGuard {
        let home = self.root.join("provider-home");
        let db = home.join(".copilot").join("session-store.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "create table if not exists sessions (id text primary key, cwd text, created_at text);",
        )
        .unwrap();
        for session_id in copilot_sessions {
            conn.execute(
                "insert or replace into sessions(id, cwd, created_at) values (?1, ?2, '2026-06-09T00:00:00Z')",
                rusqlite::params![session_id, self.team.to_string_lossy()],
            )
            .unwrap();
        }
        EnvGuard::set_many(vec![
            ("HOME", home.to_string_lossy().to_string()),
            (
                "TEAM_AGENT_RESTART_SESSION_CAPTURE_DEADLINE_MS",
                "25".to_string(),
            ),
            (
                "TEAM_AGENT_RESTART_SESSION_CAPTURE_POLL_MS",
                "5".to_string(),
            ),
        ])
    }
}

impl Drop for ResumeFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct EnvGuard {
    old: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set_many(pairs: Vec<(&'static str, String)>) -> Self {
        let old = pairs
            .iter()
            .map(|(key, _)| (*key, std::env::var(key).ok()))
            .collect::<Vec<_>>();
        for (key, value) in pairs {
            std::env::set_var(key, value);
        }
        Self { old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, old) in self.old.drain(..) {
            match old {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[derive(Default)]
struct ResumeTransport {
    spawned: Mutex<Option<SpawnResult>>,
    ownership: crate::transport::test_support::OfflineTransport,
}

impl ResumeTransport {
    fn new(workspace: &Path) -> Self {
        let state = load_runtime_state(workspace).unwrap();
        // 9d07405b / 3e3eb288: the fake session carries the fixture's real scope tags.
        Self { ownership: crate::transport::test_support::OfflineTransport::new().with_session_owner(
            workspace, crate::state::projection::team_state_key(&state), crate::state::projection::session_generation(&state).unwrap_or("")),
            ..Self::default() }
    }
}

impl Transport for ResumeTransport {
    fn kind(&self) -> BackendKind {
        BackendKind::Tmux
    }

    fn spawn_first(
        &self,
        session: &SessionName,
        window: &WindowName,
        _argv: &[String],
        _cwd: &Path,
        _env: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        let spawned = SpawnResult {
            pane_id: PaneId::new("%10"),
            session: session.clone(),
            window: window.clone(),
            child_pid: Some(10_010),
        };
        *self.spawned.lock().unwrap() = Some(spawned.clone());
        Ok(spawned)
    }

    fn spawn_into(
        &self,
        session: &SessionName,
        window: &WindowName,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        self.spawn_first(session, window, argv, cwd, env)
    }


    fn send_keys(&self, _target: &Target, _keys: &[Key]) -> Result<(), TransportError> {
        Ok(())
    }

    fn capture(
        &self,
        _target: &Target,
        range: CaptureRange,
    ) -> Result<CapturedText, TransportError> {
        Ok(CapturedText {
            text: crate::transport::test_support::READY_SCREEN.to_string(),
            range,
        })
    }

    fn query(&self, _target: &Target, _field: PaneField) -> Result<Option<String>, TransportError> {
        Ok(None)
    }

    fn liveness(&self, _pane: &PaneId) -> Result<PaneLiveness, TransportError> {
        Ok(PaneLiveness::Live)
    }

    fn list_targets(&self) -> Result<Vec<PaneInfo>, TransportError> {
        let spawned = self.spawned.lock().unwrap();
        let Some(spawned) = spawned.as_ref() else { return Ok(Vec::new()); };
        Ok(vec![PaneInfo {
            pane_id: spawned.pane_id.clone(),
            session: spawned.session.clone(),
            window_index: Some(0),
            window_name: Some(spawned.window.clone()),
            pane_index: Some(0),
            tty: None,
            current_command: Some("copilot".to_string()),
            current_path: None,
            active: true,
            pane_pid: spawned.child_pid,
            leader_env: BTreeMap::new(),
        }])
    }

    fn has_session(&self, _session: &SessionName) -> Result<bool, TransportError> {
        Ok(true)
    }

    fn session_owner(&self, session: &SessionName) -> Result<Option<crate::transport::SessionOwner>, TransportError> {
        self.ownership.session_owner(session)
    }

    fn set_session_owner_with_generation(&self, session: &SessionName, workspace: &Path, team: &str, generation: &str) -> Result<(), TransportError> {
        self.ownership.set_session_owner_with_generation(session, workspace, team, generation)
    }

    fn list_windows(&self, _session: &SessionName) -> Result<Vec<WindowName>, TransportError> {
        Ok(Vec::new())
    }


    fn kill_session(&self, _session: &SessionName) -> Result<(), TransportError> {
        Ok(())
    }

    fn kill_window(&self, _target: &Target) -> Result<(), TransportError> {
        Ok(())
    }

    fn kill_pane(&self, pane: &PaneId) -> Result<(), TransportError> {
        if pane.as_str() == "%10" {
            *self.spawned.lock().unwrap() = None;
        }
        Ok(())
    }

}

fn tmp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ta-rs-resume-recover-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}
