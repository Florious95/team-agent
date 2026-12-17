//! P0-H1-8 RED: a requested team key that is not one plain path segment is refused before
//! anything is written.
//!
//! Contract (wiki L2 `backend:lifecycle/a-new-team-gets-one-team-key-for-its-spec-state-and-session`,
//! Expected Output / Refusal): "A requested team key that is not one plain path segment (empty, `.`,
//! `..`, or containing `/`, a backslash or a `..` segment) is refused before anything is written: no
//! directory or file is created inside or outside `.team/runtime`, and `state.json` is unchanged."
//! The spec clause of the same L2 places the spec only at `.team/runtime/<team key>/team.spec.yaml`.
//!
//! Hermetic: the creation call runs against an in-memory worker transport with a ledger-owned fixture
//! caller (no real caller pane of the test runner). The event log under `.team/logs` is not team state
//! and is ignored by the tree comparison. An empty requested key is not exercised: the same L2 treats an
//! empty key as "not requested" (first non-empty of team_id/name).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::hermetic as hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serial_test::serial;
use team_agent::lifecycle::{quick_start_with_transport_in_workspace, QuickStartReport};
use team_agent::transport::{
    BackendKind, CaptureRange, CapturedText, Key, PaneField, PaneId, PaneInfo, PaneLiveness,
    SessionName, SpawnResult, Target, Transport, TransportError, WindowName,
};

fn write_team(team_dir: &Path) {
    fs::create_dir_all(team_dir.join("agents")).unwrap();
    fs::write(team_dir.join("TEAM.md"), "---\nname: keyteam\nobjective: Team key contract.\nprovider: fake\n---\n\nTeam.\n").unwrap();
    fs::write(
        team_dir.join("agents/w.md"),
        "---\nname: w\nrole: Worker\nprovider: fake\nmodel: null\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nWorker.\n",
    )
    .unwrap();
}

/// Every path under `root` (relative), except the event log.
fn tree(root: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if relative == ".team/logs" || relative.starts_with(".team/logs/") {
                continue;
            }
            out.insert(relative);
            if path.is_dir() && !path.is_symlink() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

fn is_created(report: &Result<QuickStartReport, team_agent::lifecycle::LifecycleError>) -> bool {
    matches!(report, Ok(QuickStartReport::Ready { .. }) | Ok(QuickStartReport::Partial { .. }))
}

#[test]
#[serial(env)]
fn a_team_key_that_is_not_one_plain_segment_is_refused_before_anything_is_written() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let env = hermetic_guard::HermeticTestEnv::enter_with_leader("p0h1-8-team-key");
    let mut violations = Vec::new();
    for (index, key) in ["../x", "..", ".", "a/b", "x/../y", "a\\b"].iter().enumerate() {
        let workspace = env.workspace(&format!("p0h1-8-ws{index}"));
        super::launch_spawn::seed_healthy_coordinator(&workspace);
        let team_dir = workspace.join("roles");
        write_team(&team_dir);
        let before = tree(&workspace);
        let state_before = fs::read(workspace.join(".team/runtime/state.json")).ok();
        let transport = RecordingTransport::default();
        let result = quick_start_with_transport_in_workspace(&workspace, &team_dir, None, true, Some(key), &transport);
        let after = tree(&workspace);
        let created: Vec<&String> = after.difference(&before).collect();
        let state_after = fs::read(workspace.join(".team/runtime/state.json")).ok();
        let spawned = transport.spawned_windows();
        if is_created(&result) || !created.is_empty() || state_after != state_before || !spawned.is_empty() {
            violations.push(format!(
                "key {key:?}: result={result:?}; new paths={created:?}; state.json changed={}; spawned={spawned:?}",
                state_after != state_before
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "team-key L2 violated: a requested team key that is not one plain path segment is refused before anything \
         is written: no directory or file is created inside or outside .team/runtime, and state.json is unchanged.\n{}",
        violations.join("\n")
    );
}

#[test]
#[serial(env)]
fn a_plain_team_key_still_creates_the_team_under_the_runtime_folder() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let env = hermetic_guard::HermeticTestEnv::enter_with_leader("p0h1-8-plain-key");
    let workspace = env.workspace("p0h1-8-plain");
    super::launch_spawn::seed_healthy_coordinator(&workspace);
    let team_dir = workspace.join("roles");
    write_team(&team_dir);
    let transport = RecordingTransport::default();
    let result = quick_start_with_transport_in_workspace(&workspace, &team_dir, None, true, Some("plainkey"), &transport);
    assert!(is_created(&result), "team-key L2: a plain requested key creates the team; result={result:?}");
    assert!(
        workspace.join(".team/runtime/plainkey/team.spec.yaml").is_file(),
        "team-key L2: the spec is written to .team/runtime/<team key>/team.spec.yaml"
    );
}

#[derive(Default)]
struct Recorded {
    session_present: bool,
    panes: BTreeMap<String, PaneInfo>,
    windows: Vec<String>,
    next: u32,
}

#[derive(Clone, Default)]
struct RecordingTransport {
    state: Arc<Mutex<Recorded>>,
}

impl RecordingTransport {
    fn spawned_windows(&self) -> Vec<String> {
        self.state.lock().unwrap().windows.clone()
    }

    fn spawn(&self, session: &SessionName, window: &WindowName) -> Result<SpawnResult, TransportError> {
        let mut state = self.state.lock().unwrap();
        state.next += 1;
        let pid = 20_000 + state.next;
        let pane_id = PaneId::new(format!("%{}", state.next));
        state.session_present = true;
        state.windows.push(window.as_str().to_string());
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
        Some("/private/tmp/ta-p0h1-8-recording.sock".into())
    }
    fn spawn_first(&self, session: &SessionName, window: &WindowName, _argv: &[String], _cwd: &Path, _env: &BTreeMap<String, String>) -> Result<SpawnResult, TransportError> {
        self.spawn(session, window)
    }
    fn spawn_into(&self, session: &SessionName, window: &WindowName, _argv: &[String], _cwd: &Path, _env: &BTreeMap<String, String>) -> Result<SpawnResult, TransportError> {
        self.spawn(session, window)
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

