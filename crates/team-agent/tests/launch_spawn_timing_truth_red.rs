//! P0-H1-1 RED: launch-time `worker.spawn_timing` events report what happened.
//!
//! Contract (wiki L2 `backend:lifecycle/each-teammate-is-spawned-into-its-own-window-of-the-team-session`,
//! Boundary Rules): "one `worker.spawn_timing` event per started worker with `source: launch`
//! whose `tmux_start_mode` names the tmux call that actually created that worker's window
//! (`new-session` for the spawn that opened the session, `new-window` for each later one) and
//! whose `command_plan_ms`, `transport_spawn_ms`, `pane_verify_ms` and
//! `startup_prompt_handler_ms` are the measured durations of that worker's own steps, never
//! fixed placeholders".
//!
//! Deterministic and hermetic: an in-memory transport records which tmux call created each
//! window and spends a fixed 40 ms inside every spawn call, so a measured `transport_spawn_ms`
//! is at least 40; no tmux, no caller pane, no provider process.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic::HermeticTestEnv) {}

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use serial_test::serial;
use team_agent::event_log::EventLog;
use team_agent::lifecycle::launch_with_transport_in_workspace;
use team_agent::model::paths::runtime_spec_path;
use team_agent::transport::{
    BackendKind, CaptureRange, CapturedText, Key, PaneField, PaneId, PaneInfo, PaneLiveness,
    SessionName, SpawnResult, Target, Transport, TransportError, WindowName,
};

const TEAM: &str = "timingteam";
const SPAWN_DELAY_MS: u64 = 40;

fn write_team(team_dir: &Path, workers: &[&str]) {
    fs::create_dir_all(team_dir.join("agents")).unwrap();
    fs::write(
        team_dir.join("TEAM.md"),
        format!("---\nname: {TEAM}\nobjective: Spawn timing contract.\nprovider: fake\n---\n\nTeam.\n"),
    )
    .unwrap();
    for name in workers {
        fs::write(
            team_dir.join("agents").join(format!("{name}.md")),
            format!("---\nname: {name}\nrole: Worker {name}\nprovider: fake\nmodel: null\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\n{name} body.\n"),
        )
        .unwrap();
    }
}

#[test]
#[serial(env)]
fn launch_spawn_timing_events_name_the_real_tmux_call_and_measured_durations() {
    let env = hermetic::HermeticTestEnv::enter("p0h1-1-timing");
    env.scrub_tmux();
    env.assert_no_real_tmux();
    let workspace = env.workspace("p0h1-1-timing");
    let team_dir = workspace.join("roles");
    write_team(&team_dir, &["w1", "w2", "w3"]);
    let spec = team_agent::compiler::compile_team(&team_dir).expect("compile team folder");
    let spec_path = runtime_spec_path(&workspace, TEAM);
    fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
    fs::write(&spec_path, team_agent::model::yaml::dumps(&spec)).unwrap();

    let transport = RecordingTransport { spawn_delay: Duration::from_millis(SPAWN_DELAY_MS), ..RecordingTransport::default() };
    let report = launch_with_transport_in_workspace(&workspace, &spec_path, false, true, true, &transport)
        .expect("launch of the compiled team");
    assert_eq!(report.started.len(), 3, "setup: all three workers start; report={report:?}");
    let spawns = transport.spawns();
    assert_eq!(spawns.first().map(|(call, _)| *call), Some("new-session"), "setup: the first spawn opens the session; spawns={spawns:?}");

    let events: Vec<Value> = EventLog::new(&workspace).tail(0).expect("read events");
    let mut violations = Vec::new();
    for (call, window) in &spawns {
        let Some(event) = events.iter().find(|event| {
            event.get("event").and_then(Value::as_str) == Some("worker.spawn_timing")
                && event.get("source").and_then(Value::as_str) == Some("launch")
                && event.get("agent_id").and_then(Value::as_str) == Some(window.as_str())
        }) else {
            violations.push(format!("{window}: no launch worker.spawn_timing event"));
            continue;
        };
        if event.get("tmux_start_mode").and_then(Value::as_str) != Some(*call) {
            violations.push(format!(
                "{window}: tmux_start_mode must name the tmux call that created its window ({call}); event={event}"
            ));
        }
        let transport_ms = event.get("transport_spawn_ms").and_then(Value::as_u64).unwrap_or(0);
        if transport_ms < SPAWN_DELAY_MS {
            violations.push(format!(
                "{window}: transport_spawn_ms must be the measured duration of its own spawn call (each took >= {SPAWN_DELAY_MS} ms), got {transport_ms}; event={event}"
            ));
        }
        let parts: u64 = ["command_plan_ms", "transport_spawn_ms", "pane_verify_ms", "startup_prompt_handler_ms"]
            .iter()
            .map(|field| event.get(*field).and_then(Value::as_u64).unwrap_or(0))
            .sum();
        if parts == 0 {
            violations.push(format!("{window}: all four sub-timings are 0 placeholders; event={event}"));
        }
    }
    assert!(
        violations.is_empty(),
        "spawn L2 violated: each launch worker.spawn_timing event names the tmux call that actually created the worker's window \
         (new-session for the spawn that opened the session, new-window afterwards) and carries measured sub-timings, never fixed placeholders.\n{}",
        violations.join("\n")
    );
}

#[derive(Default)]
struct Recorded {
    session_present: bool,
    panes: BTreeMap<String, PaneInfo>,
    /// (tmux call, window) in call order.
    spawns: Vec<(&'static str, String)>,
    next: u32,
}

#[derive(Clone, Default)]
struct RecordingTransport {
    state: Arc<Mutex<Recorded>>,
    spawn_delay: Duration,
}

impl RecordingTransport {
    fn spawns(&self) -> Vec<(&'static str, String)> {
        self.state.lock().unwrap().spawns.clone()
    }

    fn spawn(&self, call: &'static str, session: &SessionName, window: &WindowName) -> Result<SpawnResult, TransportError> {
        // The tmux call itself takes a known, measurable time.
        std::thread::sleep(self.spawn_delay);
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        let pid = 20_000 + state.next;
        let pane_id = PaneId::new(format!("%{}", state.next));
        state.session_present = true;
        state.spawns.push((call, window.as_str().to_string()));
        state.panes.insert(
            pane_id.as_str().to_string(),
            PaneInfo {
                pane_id: pane_id.clone(),
                session: session.clone(),
                window_index: None,
                window_name: Some(window.clone()),
                pane_index: None,
                tty: None,
                current_command: Some("team-agent-fake-worker".into()),
                current_path: None,
                active: true,
                pane_pid: Some(pid),
                leader_env: BTreeMap::new(),
            },
        );
        Ok(SpawnResult { pane_id, session: session.clone(), window: window.clone(), child_pid: Some(pid) })
    }
}

impl Transport for RecordingTransport {
    fn kind(&self) -> BackendKind {
        BackendKind::Tmux
    }
    fn tmux_endpoint(&self) -> Option<String> {
        Some("/private/tmp/ta-p0h1-1-recording.sock".into())
    }
    fn spawn_first(&self, session: &SessionName, window: &WindowName, _argv: &[String], _cwd: &Path, _env: &BTreeMap<String, String>) -> Result<SpawnResult, TransportError> {
        self.spawn("new-session", session, window)
    }
    fn spawn_into(&self, session: &SessionName, window: &WindowName, _argv: &[String], _cwd: &Path, _env: &BTreeMap<String, String>) -> Result<SpawnResult, TransportError> {
        self.spawn("new-window", session, window)
    }
    fn send_keys(&self, _target: &Target, _keys: &[Key]) -> Result<(), TransportError> {
        Ok(())
    }
    fn capture(&self, _target: &Target, range: CaptureRange) -> Result<CapturedText, TransportError> {
        Ok(CapturedText { text: String::new(), range })
    }
    fn query(&self, _target: &Target, _field: PaneField) -> Result<Option<String>, TransportError> {
        Ok(None)
    }
    fn liveness(&self, pane: &PaneId) -> Result<PaneLiveness, TransportError> {
        Ok(if self.state.lock().unwrap().panes.contains_key(pane.as_str()) { PaneLiveness::Live } else { PaneLiveness::Dead })
    }
    fn has_pane(&self, pane: &PaneId) -> Result<Option<bool>, TransportError> {
        Ok(Some(self.state.lock().unwrap().panes.contains_key(pane.as_str())))
    }
    fn list_targets(&self) -> Result<Vec<PaneInfo>, TransportError> {
        Ok(self.state.lock().unwrap().panes.values().cloned().collect())
    }
    fn has_session(&self, _session: &SessionName) -> Result<bool, TransportError> {
        Ok(self.state.lock().unwrap().session_present)
    }
    fn list_windows(&self, _session: &SessionName) -> Result<Vec<WindowName>, TransportError> {
        Ok(self.state.lock().unwrap().panes.values().filter_map(|pane| pane.window_name.clone()).collect())
    }
    fn kill_session(&self, _session: &SessionName) -> Result<(), TransportError> {
        let mut state = self.state.lock().unwrap();
        state.session_present = false;
        state.panes.clear();
        Ok(())
    }
    fn kill_window(&self, target: &Target) -> Result<(), TransportError> {
        if let Target::Pane(pane) = target {
            self.state.lock().unwrap().panes.remove(pane.as_str());
        }
        Ok(())
    }
}

