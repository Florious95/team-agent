//! P0-H1-6b RED: the provider-env record lists exactly what a profile launch applies.
//!
//! Contract (wiki L2 `backend:lifecycle/a-role-that-names-a-profile-starts-with-that-profiles-settings`):
//! - State / Branches: "Claude-family `official_api` exports `ANTHROPIC_BASE_URL`, `ANTHROPIC_API_KEY` and
//!   `ANTHROPIC_MODEL` from the profile and drops an inherited `ANTHROPIC_AUTH_TOKEN`; Claude-family
//!   `compatible_api` exports `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN` (falling back to the profile
//!   API key) and `ANTHROPIC_MODEL`, and drops `ANTHROPIC_API_KEY`."
//! - Boundary Rules: "The record lists exactly what the launch applies: a key the launch drops is never
//!   also listed as exported (a Claude-family `official_api` record has `unset ANTHROPIC_AUTH_TOKEN` and no
//!   `export ANTHROPIC_AUTH_TOKEN`, whatever `AUTH_TOKEN` the profile holds)".
//!
//! Deterministic and hermetic: the launch runs against an in-memory transport (no provider process is
//! started and the fake endpoint is never contacted); the record file is read from the workspace.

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

use serial_test::serial;
use team_agent::lifecycle::launch_with_transport_in_workspace;
use team_agent::model::paths::runtime_spec_path;
use team_agent::transport::{
    BackendKind, CaptureRange, CapturedText, Key, PaneField, PaneId, PaneInfo, PaneLiveness,
    SessionName, SpawnResult, Target, Transport, TransportError, WindowName,
};

const TEAM: &str = "envrecordteam";

fn claude_role(name: &str, auth_mode: &str, profile: &str) -> String {
    format!(
        "---\nname: {name}\nrole: Worker {name}\nprovider: claude\nmodel: claude-haiku-5-5\nauth_mode: {auth_mode}\nprofile: {profile}\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\n{name} body.\n"
    )
}

fn recorded_profile_roster(workspace: &Path, roles: &[(&str, &str, &str)], profiles: &[(&str, &str)]) -> std::path::PathBuf {
    let team_dir = workspace.join("roles");
    fs::create_dir_all(team_dir.join("agents")).unwrap();
    fs::write(
        team_dir.join("TEAM.md"),
        format!("---\nname: {TEAM}\nobjective: Provider env record contract.\nprovider: claude\n---\n\nTeam.\n"),
    )
    .unwrap();
    for (name, auth_mode, profile) in roles {
        fs::write(team_dir.join("agents").join(format!("{name}.md")), claude_role(name, auth_mode, profile)).unwrap();
    }
    // `<workspace>/profiles` is one of the profile lookup folders.
    fs::create_dir_all(workspace.join("profiles")).unwrap();
    for (name, body) in profiles {
        fs::write(workspace.join("profiles").join(format!("{name}.env")), body).unwrap();
    }
    let spec = team_agent::compiler::compile_team(&team_dir).expect("compile team folder");
    let spec_path = runtime_spec_path(workspace, TEAM);
    fs::create_dir_all(spec_path.parent().unwrap()).unwrap();
    fs::write(&spec_path, team_agent::model::yaml::dumps(&spec)).unwrap();
    spec_path
}

#[test]
#[serial(env)]
fn missing_api_credential_refuses_before_spawn_in_both_profile_modes() {
    let env = hermetic::HermeticTestEnv::enter("missing-profile-credential");
    env.scrub_tmux();
    // No native authentication is contacted; only controlled spawn requests are recorded.
    let _scrubbed: Vec<_> = ["API_KEY", "AUTH_TOKEN", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "OPENAI_API_KEY"]
        .into_iter().map(|key| env.with_env(key, "")).collect();
    let mut failures = Vec::new();
    for (tag, mode, extra) in [("official", "official_api", ""), ("compatible", "compatible_api", ""),
        ("dropped-token", "official_api", "AUTH_TOKEN=fixture-dropped-value\n")] {
        let ws = env.workspace(tag);
        let profile = format!("AUTH_MODE={mode}\nBASE_URL=http://127.0.0.1:9\nAPI_KEY=   \n{extra}");
        let spec = recorded_profile_roster(&ws, &[("worker", mode, "incomplete")], &[("incomplete", &profile)]);
        let transport = RecordingTransport::default();
        let result = launch_with_transport_in_workspace(&ws, &spec, false, true, true, &transport);
        let error = result.err().map(|e| e.to_string()).unwrap_or_default();
        let reason = error.to_ascii_lowercase();
        assert!(!reason.contains("fixture-dropped-value"), "refusal exposed a credential");
        if !transport.spawned_windows().is_empty() || !reason.contains("incomplete")
            || !(reason.contains("key") || reason.contains("token")) {
            failures.push((tag, transport.spawned_windows(), error));
        }
    }
    assert!(failures.is_empty(), "expected a named missing-credential refusal and no worker spawn: {failures:?}");
}

/// Records of one launch: agent id -> (unset keys, exported keys).
fn launch_and_read_records(tag: &str, roles: &[(&str, &str, &str)], profiles: &[(&str, &str)]) -> BTreeMap<String, (Vec<String>, Vec<String>)> {
    let env = hermetic::HermeticTestEnv::enter(tag);
    env.scrub_tmux();
    env.assert_no_real_tmux();
    let workspace = env.workspace(tag);
    let spec_path = recorded_profile_roster(&workspace, roles, profiles);
    let transport = RecordingTransport::default();
    launch_with_transport_in_workspace(&workspace, &spec_path, false, true, true, &transport)
        .expect("profile launch of the compiled team");
    let mut records = BTreeMap::new();
    for (name, _, _) in roles {
        assert!(transport.spawned_windows().iter().any(|window| window == name), "missing worker {name}");
        let path = workspace.join(".team/runtime/provider-env").join(format!("{name}.env"));
        let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("setup: provider-env record {path:?} missing: {error}"));
        let unset = text.lines().filter_map(|line| line.strip_prefix("unset ")).map(str::to_string).collect();
        let export = text
            .lines()
            .filter_map(|line| line.strip_prefix("export "))
            .filter_map(|pair| pair.split_once('=').map(|(key, _)| key.to_string()))
            .collect();
        records.insert(name.to_string(), (unset, export));
    }
    records
}

const FULL_OFFICIAL: &str = "AUTH_MODE=official_api\nBASE_URL=http://127.0.0.1:9\nAPI_KEY=sk-test-not-real\nAUTH_TOKEN=tok-test-not-real\nMODEL=claude-haiku-5-5\n";
const FULL_COMPATIBLE: &str = "AUTH_MODE=compatible_api\nBASE_URL=http://127.0.0.1:9\nAPI_KEY=sk-test-not-real\nAUTH_TOKEN=tok-test-not-real\nMODEL=claude-haiku-5-5\n";

#[test]
#[serial(env)]
fn valid_profile_credentials_still_start_the_requested_worker() {
    let records = launch_and_read_records("credential-alternatives",
        &[("token", "compatible_api", "tokenonly"), ("fallback", "compatible_api", "fallback"), ("official", "official_api", "official")],
        &[("tokenonly", "AUTH_MODE=compatible_api\nBASE_URL=http://127.0.0.1:9\nAUTH_TOKEN=fixture-token\n"),
          ("fallback", "AUTH_MODE=compatible_api\nBASE_URL=http://127.0.0.1:9\nAPI_KEY=fixture-key\n"),
          ("official", "AUTH_MODE=official_api\nAPI_KEY=fixture-key\n")]);
    for (name, key) in [("token", "ANTHROPIC_AUTH_TOKEN"), ("fallback", "ANTHROPIC_AUTH_TOKEN"), ("official", "ANTHROPIC_API_KEY")] {
        assert!(records[name].1.iter().any(|k| k == key), "worker {name} missing {key}");
    }
}

#[test]
#[serial(env)]
fn official_api_record_never_exports_the_auth_token_it_drops() {
    let records = launch_and_read_records(
        "p0h1-6b-official",
        &[("epsilon", "official_api", "fullofficial")],
        &[("fullofficial", FULL_OFFICIAL)],
    );
    let (unset, export) = &records["epsilon"];
    let dropped_and_exported: Vec<&String> = unset.iter().filter(|key| export.contains(key)).collect();
    assert!(
        unset.iter().any(|key| key == "ANTHROPIC_AUTH_TOKEN")
            && !export.iter().any(|key| key == "ANTHROPIC_AUTH_TOKEN")
            && dropped_and_exported.is_empty(),
        "profile L2 violated: the provider-env record lists exactly what the launch applies; a Claude-family \
         official_api record has `unset ANTHROPIC_AUTH_TOKEN` and no `export ANTHROPIC_AUTH_TOKEN`, whatever \
         AUTH_TOKEN the profile holds; unset={unset:?} export={export:?} both={dropped_and_exported:?}"
    );
    for key in ["ANTHROPIC_BASE_URL", "ANTHROPIC_API_KEY", "ANTHROPIC_MODEL"] {
        assert!(export.iter().any(|exported| exported == key), "profile L2: official_api exports {key}; export={export:?}");
    }
}

#[test]
#[serial(env)]
fn compatible_api_record_drops_the_api_key_and_exports_the_auth_token() {
    let records = launch_and_read_records(
        "p0h1-6b-compatible",
        &[("zeta", "compatible_api", "fullcompatible")],
        &[("fullcompatible", FULL_COMPATIBLE)],
    );
    let (unset, export) = &records["zeta"];
    let dropped_and_exported: Vec<&String> = unset.iter().filter(|key| export.contains(key)).collect();
    assert!(
        unset.iter().any(|key| key == "ANTHROPIC_API_KEY")
            && !export.iter().any(|key| key == "ANTHROPIC_API_KEY")
            && export.iter().any(|key| key == "ANTHROPIC_AUTH_TOKEN")
            && dropped_and_exported.is_empty(),
        "profile L2: a Claude-family compatible_api record drops ANTHROPIC_API_KEY, exports ANTHROPIC_AUTH_TOKEN, \
         and never lists a dropped key as exported; unset={unset:?} export={export:?}"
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
        Some("/private/tmp/ta-p0h1-6b-recording.sock".into())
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
        Ok(CapturedText { text: "Claude Code\n> ".into(), range })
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

