//! Communication-mode runtime-contract assembly RED (prompt-slim, ruling 2026-12-05).
//!
//! The observation boundary is the real quick-start command plan captured by a
//! transport (Copilot workers carry the prompt in their per-worker AGENTS.md).
//! Each official mode must yield exactly the three-sentence teammate core of the
//! spawned-teammate prompt contract, with its own sentence 2, then the role body.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use crate::hermetic as hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use team_agent::communication_mode::CommunicationMode;
use team_agent::lifecycle::quick_start_with_transport_in_workspace;
use team_agent::transport::{ BackendKind, CaptureRange, CapturedText, InjectStage, Key, PaneField, PaneId, PaneInfo, SessionName, SpawnResult, Target, Transport, TransportError, WindowName };

/// Retired mode heading; the slim prompt carries no Markdown headings at all.
const CONTRACT_HEADING_PREFIX: &str = "# Team Agent communication contract: ";
const SEND: &str = "team_orchestrator.send_message";
const STATUS: &str = "team_orchestrator.get_team_status";
const ROLE: &str = "Communication Worker";
const S3: &str = "Reply only to actionable requests or task messages, never to pure ACKs, and go silent only after reporting.";

fn s1(id: &str) -> String {
    format!(
        "You are Team Agent worker `{id}` (role `{ROLE}`), a teammate in a persistent team, not a disposable sub-agent; teammates see and review your work."
    )
}

fn s2(mode: CommunicationMode) -> String {
    match mode {
        CommunicationMode::LeaderCentric => format!(
            "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {SEND}(to='leader', content='...') (peers: to='<agent_id>' or '*'; optional: {STATUS}())."
        ),
        CommunicationMode::Orchestrated => format!(
            "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {SEND}(content='...') on the task's declared channel (optional: {STATUS}())."
        ),
    }
}

fn core(id: &str, mode: CommunicationMode) -> String {
    format!("{} {} {S3}", s1(id), s2(mode))
}

fn body_after_core<'a>(prompt: &'a str, id: &str, mode: CommunicationMode) -> Option<&'a str> {
    prompt
        .strip_prefix(&format!("{}\n\n", core(id, mode)))
        .map(str::trim)
}

#[test]
#[serial_test::serial(env)]
fn t06_each_official_mode_selects_one_runtime_contract_in_real_spawn_prompt() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let _hermetic = hermetic_guard::HermeticTestEnv::enter_with_leader("communication-mode-official");
    #[cfg(unix)]
    std::os::unix::fs::symlink(hermetic_guard::fixture_tmux_binary(), _hermetic.root().join("tmux"))
        .expect("isolate tmux on the provider-free PATH");
    let _path = _hermetic.with_env("PATH", &format!("{}:/usr/bin:/bin", _hermetic.root().display()));
    let root = fixture("official", None);
    super::launch_spawn::seed_healthy_coordinator(&root);
    let transport = RecordingTransport::default();
    quick_start_with_transport_in_workspace(
        &root,
        &root,
        None,
        true,
        Some("communication-contract-red"),
        &transport,
    )
    .expect("official modes must reach real worker command assembly");

    let spawns = transport.spawns.lock().unwrap();
    assert_eq!(
        spawns.len(),
        CommunicationMode::ALL.len(),
        "T06: fixture must exercise every product-catalog mode exactly once"
    );
    for mode in CommunicationMode::ALL.iter().copied() {
        let id = mode.as_str();
        let spawn = spawns
            .iter()
            .find(|spawn| spawn.window.as_str().contains(id))
            .unwrap_or_else(|| panic!("T06/{id}: no spawn recorded for product-catalog mode"));
        let prompt = spawn_prompt(spawn);
        let worker = format!("worker_{id}");
        let sentinel = format!("ROLE BODY SENTINEL {id}");
        assert_eq!(
            body_after_core(&prompt, &worker, mode),
            Some(sentinel.as_str()),
            "T06/{id}: spawned-teammate L2 State/Branches: the assembled launch prompt must be exactly the three-sentence teammate core for mode {id}, one blank line, then the role body; prompt={prompt:?}"
        );
        for other in CommunicationMode::ALL
            .iter()
            .copied()
            .filter(|other| *other != mode)
        {
            assert!(
                !prompt.contains(&s2(other)),
                "T06/{id}: the prompt carries the other mode's sentence 2 ({}); prompt={prompt:?}",
                other.as_str()
            );
        }
        assert!(
            !prompt.contains(CONTRACT_HEADING_PREFIX)
                && !prompt.contains("# Team Agent Teammate Runtime Contract")
                && !prompt.contains("report_result"),
            "T06/{id}: spawned-teammate L2 Boundary: no headings and never report_result; prompt={prompt:?}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn t06_selected_templates_project_the_two_signed_communication_boundaries() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let _hermetic = hermetic_guard::HermeticTestEnv::enter_with_leader("communication-mode-semantics");
    #[cfg(unix)]
    std::os::unix::fs::symlink(hermetic_guard::fixture_tmux_binary(), _hermetic.root().join("tmux"))
        .expect("isolate tmux on the provider-free PATH");
    let _path = _hermetic.with_env("PATH", &format!("{}:/usr/bin:/bin", _hermetic.root().display()));
    let root = fixture("semantics", None);
    super::launch_spawn::seed_healthy_coordinator(&root);
    let transport = RecordingTransport::default();
    quick_start_with_transport_in_workspace(
        &root,
        &root,
        None,
        true,
        Some("communication-contract-semantics"),
        &transport,
    )
    .expect("official modes must assemble");
    let spawns = transport.spawns.lock().unwrap();
    let prompt = |mode: CommunicationMode| {
        let id = mode.as_str();
        let spawn = spawns
            .iter()
            .find(|spawn| spawn.window.as_str().contains(id))
            .unwrap_or_else(|| panic!("T06/{id}: missing recorded spawn"));
        spawn_prompt(spawn)
    };

    let leader = prompt(CommunicationMode::LeaderCentric);
    for marker in [
        "Terminal output is never delivered",
        "before ending any actionable task or when blocked, report the outcome with",
        "team_orchestrator.send_message(to='leader', content='...')",
        "(peers: to='<agent_id>' or '*'; optional: team_orchestrator.get_team_status())",
        S3,
    ] {
        assert!(
            leader.contains(marker),
            "T06/leader_centric: spawned-teammate L2 sentence 2/3 must carry {marker:?}; prompt={leader:?}"
        );
    }

    let orchestrated = prompt(CommunicationMode::Orchestrated);
    for marker in [
        "Terminal output is never delivered",
        "report the outcome with team_orchestrator.send_message(content='...') on the task's declared channel (optional: team_orchestrator.get_team_status())",
        S3,
    ] {
        assert!(
            orchestrated.contains(marker),
            "T06/orchestrated: spawned-teammate L2 sentence 2/3 must carry {marker:?}; prompt={orchestrated:?}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn t07_final_spawn_prompt_does_not_leak_leader_centric_obligations_into_orchestrated() {
    if hermetic_guard::HermeticTestEnv::rerun_in_terminal() {
        return;
    }
    let _hermetic = hermetic_guard::HermeticTestEnv::enter_with_leader("communication-mode-negative-boundary");
    #[cfg(unix)]
    std::os::unix::fs::symlink(hermetic_guard::fixture_tmux_binary(), _hermetic.root().join("tmux"))
        .expect("isolate tmux on the provider-free PATH");
    let _path = _hermetic.with_env("PATH", &format!("{}:/usr/bin:/bin", _hermetic.root().display()));
    let root = fixture("negative-boundary", None);
    super::launch_spawn::seed_healthy_coordinator(&root);
    let transport = RecordingTransport::default();
    quick_start_with_transport_in_workspace(
        &root,
        &root,
        None,
        true,
        Some("communication-contract-negative-boundary"),
        &transport,
    )
    .expect("official modes must assemble");
    let spawns = transport.spawns.lock().unwrap();
    let orchestrated = spawns
        .iter()
        .find(|spawn| {
            spawn
                .window
                .as_str()
                .contains(CommunicationMode::Orchestrated.as_str())
        })
        .map(spawn_prompt)
        .expect("T07/orchestrated: missing recorded spawn");

    let orchestrated_worker = format!("worker_{}", CommunicationMode::Orchestrated.as_str());
    for required in [s1(&orchestrated_worker), S3.to_string()] {
        assert!(
            orchestrated.contains(&required),
            "T07/orchestrated positive control: the shared sentences 1 and 3 must stay; missing {required:?}; prompt={orchestrated:?}"
        );
    }

    let default_root = default_fixture("leader-centric-positive-control");
    let default_transport = RecordingTransport::default();
    quick_start_with_transport_in_workspace(
        &default_root,
        &default_root,
        None,
        true,
        Some("communication-contract-default-positive-control"),
        &default_transport,
    )
    .expect("omitted communication_mode must assemble as leader_centric");
    let default_spawns = default_transport.spawns.lock().unwrap();
    let default_prompt = default_spawns
        .first()
        .map(spawn_prompt)
        .expect("T07/leader_centric positive control: missing recorded default spawn");
    assert_eq!(
        body_after_core(&default_prompt, "worker_default", CommunicationMode::LeaderCentric),
        Some("ROLE BODY SENTINEL default"),
        "T07/leader_centric positive control: an omitted mode must give exactly the leader_centric core then the body; prompt={default_prompt:?}"
    );

    let leaked = [
        "to='leader'",
        "Progress, blockers, questions:",
        "When you receive a message from the leader or a teammate, you MUST respond",
    ]
    .into_iter()
    .filter(|forbidden| orchestrated.contains(forbidden))
    .collect::<Vec<_>>();
    assert!(
        leaked.is_empty(),
        "T07/orchestrated: spawned-teammate L2 Boundary: an orchestrated prompt never names to='leader' nor any leader_centric duty; leaked {leaked:?}; prompt={orchestrated:?}"
    );
}

#[test]
fn t06_third_mode_is_rejected_before_any_worker_command_is_assembled() {
    let root = fixture("unknown", Some("synthetic_third_mode"));
    let transport = RecordingTransport::default();
    let error = quick_start_with_transport_in_workspace(
        &root,
        &root,
        None,
        true,
        Some("communication-contract-unknown"),
        &transport,
    )
    .expect_err("T06: a third runtime contract shape must fail closed before launch");
    assert!(
        error.to_string().contains("communication_mode")
            && error.to_string().contains("synthetic_third_mode"),
        "T06: rejection must identify the invalid communication mode; error={error}"
    );
    assert!(
        transport.spawns.lock().unwrap().is_empty(),
        "T06: invalid mode must not leave a partially launched roster"
    );
}

fn fixture(tag: &str, team_mode: Option<&str>) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "communication-mode-runtime-red-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("agents")).unwrap();
    let team_mode = team_mode
        .map(|mode| format!("communication_mode: {mode}\n"))
        .unwrap_or_default();
    std::fs::write(
        root.join("TEAM.md"),
        format!(
            "---\nname: communication-mode-runtime-red\nprovider: claude\n{team_mode}---\n\nTeam fixture.\n"
        ),
    )
    .unwrap();
    for mode in CommunicationMode::ALL.iter().copied() {
        let id = mode.as_str();
        std::fs::write(
            root.join("agents").join(format!("worker_{id}.md")),
            format!(
                "---\nname: worker_{id}\nrole: Communication Worker\nprovider: copilot\nmodel: gpt-5.5\ndangerously_skip_permissions: false\ncommunication_mode: {id}\ntools:\n  - mcp_team\n---\n\nROLE BODY SENTINEL {id}\n"
            ),
        )
        .unwrap();
    }
    root
}

fn default_fixture(tag: &str) -> PathBuf {
    let root = fixture(tag, None);
    for mode in CommunicationMode::ALL {
        std::fs::remove_file(
            root.join("agents")
                .join(format!("worker_{}.md", mode.as_str())),
        )
        .unwrap();
    }
    std::fs::write(
        root.join("agents").join("worker_default.md"),
        "---\nname: worker_default\nrole: Communication Worker\nprovider: copilot\nmodel: gpt-5.5\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nROLE BODY SENTINEL default\n",
    )
    .unwrap();
    root
}

/// The Copilot worker carries the assembled prompt verbatim in the per-worker
/// AGENTS.md that its spawn env `COPILOT_CUSTOM_INSTRUCTIONS_DIRS` points at.
fn spawn_prompt(spawn: &RecordedSpawn) -> String {
    spawn
        .instructions_dir
        .as_ref()
        .and_then(|dir| std::fs::read_to_string(Path::new(dir).join("AGENTS.md")).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
struct RecordedSpawn {
    window: WindowName,
    instructions_dir: Option<String>,
}

#[derive(Debug, Default)]
struct RecordingTransport {
    spawns: Mutex<Vec<RecordedSpawn>>,
}

impl Transport for RecordingTransport {
    fn kind(&self) -> BackendKind {
        BackendKind::Tmux
    }

    fn spawn_first(
        &self,
        session: &SessionName,
        window: &WindowName,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        self.spawn_into(session, window, argv, cwd, env)
    }

    fn spawn_into(
        &self,
        session: &SessionName,
        window: &WindowName,
        _argv: &[String],
        _cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<SpawnResult, TransportError> {
        let mut spawns = self.spawns.lock().unwrap();
        spawns.push(RecordedSpawn {
            window: window.clone(),
            instructions_dir: env.get("COPILOT_CUSTOM_INSTRUCTIONS_DIRS").cloned(),
        });
        Ok(SpawnResult {
            pane_id: PaneId::new(format!("%{}", spawns.len())),
            session: session.clone(),
            window: window.clone(),
            child_pid: Some(30_000 + spawns.len() as u32),
        })
    }


    fn send_keys(&self, _target: &Target, _keys: &[Key]) -> Result<(), TransportError> {
        Ok(())
    }
    fn capture(
        &self,
        _target: &Target,
        range: CaptureRange,
    ) -> Result<CapturedText, TransportError> {
        // A ready Copilot screen ends the startup-trust poll immediately.
        Ok(CapturedText {
            text: team_agent::provider::COPILOT_READY_MARKER.to_string(),
            range,
        })
    }
    fn query(&self, _target: &Target, _field: PaneField) -> Result<Option<String>, TransportError> {
        Ok(None)
    }
    fn liveness(
        &self,
        _pane: &PaneId,
    ) -> Result<team_agent::transport::PaneLiveness, TransportError> {
        Ok(team_agent::transport::PaneLiveness::Live)
    }
    fn list_targets(&self) -> Result<Vec<PaneInfo>, TransportError> {
        Ok(Vec::new())
    }
    fn has_session(&self, _session: &SessionName) -> Result<bool, TransportError> {
        // tmux keeps a session once a spawn has opened it.
        Ok(!self.spawns.lock().unwrap().is_empty())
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
}
