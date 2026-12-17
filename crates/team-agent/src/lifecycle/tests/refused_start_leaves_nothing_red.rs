//! P0-H1-3 RED: a refused team creation leaves nothing of the new team behind, and the corrected
//! retry creates the team.
//!
//! Contracts (wiki L2s):
//! - `backend:lifecycle/creating-a-team-that-already-has-runtime-state-is-refused` (session conflict):
//!   "Like every refusal raised while the new team is being launched (a session conflict, or a profile or
//!   provider refusal for one teammate), it leaves nothing of the new team behind: no
//!   `.team/runtime/<team key>/` spec, no MCP configuration file, no `teams.<team key>` entry, no session
//!   and no running teammate of it, and the previously active team stays the active team. A retry after the
//!   cause is removed creates the team; it never meets the existing-runtime answer or an unknown-identity
//!   refusal because of the refused attempt."
//! - `backend:lifecycle/a-role-that-names-a-profile-starts-with-that-profiles-settings` (Boundary Rules):
//!   "A refusal at any teammate leaves nothing of the new team behind (...), so a retry after the profile
//!   is fixed creates the team."
//!
//! Hermetic: in-memory worker transports and a ledger-owned fixture caller; no real caller pane, no
//! provider process. Lock files and the hand-shake/pane-input scratch folders are not team state.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::hermetic as hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use serial_test::serial;
use team_agent::lifecycle::{quick_start_with_transport_in_workspace, QuickStartReport};
use team_agent::transport::{
    BackendKind, CaptureRange, CapturedText, Key, PaneField, PaneId, PaneInfo, PaneLiveness,
    SessionName, SpawnResult, Target, Transport, TransportError, WindowName,
};

const FIRST: &str = "firstteam";
const SECOND: &str = "secondteam";

fn role(name: &str, extra: &str) -> String {
    format!(
        "---\nname: {name}\nrole: Worker {name}\nprovider: fake\nmodel: null\nauth_mode: subscription\ndangerously_skip_permissions: false\n{extra}tools:\n  - mcp_team\n---\n\n{name} body.\n"
    )
}

fn write_team(team_dir: &Path, name: &str, roles: &[(&str, &str)]) {
    fs::create_dir_all(team_dir.join("agents")).unwrap();
    fs::write(team_dir.join("TEAM.md"), format!("---\nname: {name}\nobjective: Refused start contract.\nprovider: fake\n---\n\nTeam.\n")).unwrap();
    for (role_name, extra) in roles {
        fs::write(team_dir.join("agents").join(format!("{role_name}.md")), role(role_name, extra)).unwrap();
    }
}

/// Paths under `.team/runtime` that carry team state (lock files and scratch folders excluded).
fn runtime_tree(workspace: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy().to_string();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".lock") || name == "mcp-handshakes" || name == "pane-input" {
                continue;
            }
            out.insert(relative);
            if path.is_dir() {
                walk(root, &path, out);
            }
        }
    }
    let root = workspace.join(".team/runtime");
    let mut out = BTreeSet::new();
    walk(&root, &root, &mut out);
    out
}

fn state(workspace: &Path) -> Value {
    serde_json::from_slice(&fs::read(workspace.join(".team/runtime/state.json")).unwrap()).unwrap()
}

fn created(report: &Result<QuickStartReport, team_agent::lifecycle::LifecycleError>) -> bool {
    matches!(report, Ok(QuickStartReport::Ready { .. }))
}

struct Case {
    _env: hermetic_guard::HermeticTestEnv,
    workspace: std::path::PathBuf,
}

impl Case {
    /// A workspace whose first team is already created and active.
    fn with_first_team(tag: &str) -> Self {
        let env = hermetic_guard::HermeticTestEnv::enter_with_leader(tag);
        let workspace = env.workspace(tag);
        super::launch_spawn::seed_healthy_coordinator(&workspace);
        let first_dir = workspace.join("first");
        write_team(&first_dir, FIRST, &[("a1", "")]);
        let first = quick_start_with_transport_in_workspace(&workspace, &first_dir, None, true, Some(FIRST), &RecordingTransport::default());
        assert!(created(&first), "setup: the first team is created; result={first:?}");
        assert_eq!(state(&workspace)["active_team_key"], FIRST, "setup: the first team is active");
        Self { _env: env, workspace }
    }

    fn assert_nothing_left(&self, label: &str, before_tree: &BTreeSet<String>, before_state: &Value, transport: &RecordingTransport, result: &Result<QuickStartReport, team_agent::lifecycle::LifecycleError>) {
        let after_tree = runtime_tree(&self.workspace);
        let after_state = state(&self.workspace);
        let added: Vec<&String> = after_tree.difference(before_tree).collect();
        let removed: Vec<&String> = before_tree.difference(&after_tree).collect();
        let mut violations = Vec::new();
        if created(result) {
            violations.push(format!("the refused start reported success: {result:?}"));
        }
        if !added.is_empty() || !removed.is_empty() {
            violations.push(format!(".team/runtime changed: added={added:?} removed={removed:?}"));
        }
        if after_state["teams"].get(SECOND).is_some() {
            violations.push(format!("state.json gained teams.{SECOND}: {}", after_state["teams"][SECOND]));
        }
        if after_state["active_team_key"] != before_state["active_team_key"] {
            violations.push(format!("active_team_key changed from {} to {}", before_state["active_team_key"], after_state["active_team_key"]));
        }
        if after_state != *before_state {
            violations.push("state.json content changed".to_string());
        }
        let live = transport.live_windows();
        if !live.is_empty() {
            violations.push(format!("teammates of the refused team still run: {live:?}"));
        }
        assert!(
            violations.is_empty(),
            "creation L2 violated ({label}): every refusal raised while the new team is being launched leaves nothing of the \
             new team behind (no .team/runtime/<team key>/ spec, no MCP configuration file, no teams.<team key> entry, no session \
             and no running teammate of it) and the previously active team stays the active team.\nresult={result:?}\n{}",
            violations.join("\n")
        );
    }
}

#[test]
#[serial(env)]
fn a_profile_refusal_during_launch_leaves_nothing_and_the_corrected_retry_creates_the_team() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let case = Case::with_first_team("p0h1-3-profile");
    let second_dir = case.workspace.join("second");
    write_team(&second_dir, SECOND, &[("b1", "profile: corpkey\n")]);
    let before_tree = runtime_tree(&case.workspace);
    let before_state = state(&case.workspace);
    let transport = RecordingTransport::default();
    let refused = quick_start_with_transport_in_workspace(&case.workspace, &second_dir, None, true, Some(SECOND), &transport);
    assert!(
        format!("{refused:?}").contains("corpkey"),
        "setup: the start is refused for the missing profile corpkey; result={refused:?}"
    );
    case.assert_nothing_left("profile refusal", &before_tree, &before_state, &transport, &refused);

    fs::create_dir_all(second_dir.join("profiles")).unwrap();
    fs::write(second_dir.join("profiles/corpkey.env"), "AUTH_MODE=subscription\n").unwrap();
    let retry = quick_start_with_transport_in_workspace(&case.workspace, &second_dir, None, true, Some(SECOND), &RecordingTransport::default());
    assert!(
        created(&retry),
        "creation L2 violated: a retry after the cause is removed creates the team; it never meets the existing-runtime \
         answer or an unknown-identity refusal because of the refused attempt; retry={retry:?}"
    );
}

#[test]
#[serial(env)]
fn a_session_conflict_leaves_nothing_of_the_new_team() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let case = Case::with_first_team("p0h1-3-conflict");
    let second_dir = case.workspace.join("second");
    write_team(&second_dir, SECOND, &[("b1", "")]);
    let before_tree = runtime_tree(&case.workspace);
    let before_state = state(&case.workspace);
    let transport = RecordingTransport { session_exists: true, ..RecordingTransport::default() };
    let refused = quick_start_with_transport_in_workspace(&case.workspace, &second_dir, None, true, Some(SECOND), &transport);
    assert!(
        format!("{refused:?}").contains("tmux session already exists"),
        "setup: the start is refused as a session conflict; result={refused:?}"
    );
    case.assert_nothing_left("session conflict", &before_tree, &before_state, &transport, &refused);
}

#[test]
#[serial(env)]
fn a_refusal_at_a_later_teammate_stops_the_earlier_ones_and_leaves_nothing() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let case = Case::with_first_team("p0h1-3-later");
    let second_dir = case.workspace.join("second");
    // Roster order is the sorted file order: b1 spawns, then b2 is refused for its missing profile.
    write_team(&second_dir, SECOND, &[("b1", ""), ("b2", "profile: corpkey\n")]);
    let before_tree = runtime_tree(&case.workspace);
    let before_state = state(&case.workspace);
    let transport = RecordingTransport::default();
    let refused = quick_start_with_transport_in_workspace(&case.workspace, &second_dir, None, true, Some(SECOND), &transport);
    assert!(format!("{refused:?}").contains("corpkey"), "setup: refused for b2's missing profile; result={refused:?}");
    case.assert_nothing_left("refusal at a later teammate", &before_tree, &before_state, &transport, &refused);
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
    /// Every has_session probe answers true (a session of that name already exists).
    session_exists: bool,
}

impl RecordingTransport {
    fn spawned_windows(&self) -> Vec<String> {
        self.state.lock().unwrap().windows.clone()
    }

    fn live_windows(&self) -> Vec<String> {
        self.state.lock().unwrap().panes.values().filter_map(|pane| pane.window_name.as_ref().map(|w| w.as_str().to_string())).collect()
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
        Some("/private/tmp/ta-p0h1-3-recording.sock".into())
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
        Ok(self.session_exists || self.state.lock().unwrap().session_present)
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

