//! ---
//! purpose: 冷启、add/clone/fork 入口拼装
//! contract:
//!   provides:
//!     - name: fork_agent
//!       what: 成员分身入口；legacy 席位一律拒绝，新席位 fork 只走 contract 管道
//! boundary:
//!   - 不读 provider 会话落盘
//! maturity: wired
//! ---
//!
//! lifecycle::launch —— 冷启 / quick-start / 危险审批探测 + add/fork / plan 起步与推进。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::model::enums::{AuthMode, PaneLiveness, Provider, ProviderEffort};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value};
use crate::state::persist::load_runtime_state;
use crate::transport::{PaneId, SessionName, Target, Transport, WindowName};

use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};

#[derive(Clone, Debug)]
pub(crate) struct ForkCaptureSeed {
    pub source_agent_id: AgentId,
    pub captured: crate::provider::CapturedSession,
    pub captured_at: String,
    pub pi_sessions_root: PathBuf,
    pub profile_dir: PathBuf,
}

use super::*;

// ── lifecycle::launch —— 冷启 / quick-start / 危险审批探测 ──────────────────

/// White-box producer/worker-engine fixture, not a public start admission path.
/// Keep unbound producer assertions separate from public caller admission.
#[cfg(test)]
pub(crate) fn materialize_unbound_state_for_test(
    workspace: &Path, team_dir: &Path, team_key: &str,
    transport: &crate::transport::test_support::OfflineTransport,
) -> Result<LaunchReport, LifecycleError> {
    let spec = crate::compiler::compile_team(team_dir)
        .map_err(|error| LifecycleError::Compile(error.to_string()))?;
    let path = crate::model::paths::runtime_spec_path(workspace, team_key);
    spec_state::write_spec_atomic(&path, &spec)?;
    let path = path.canonicalize().map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
    let mut state = spec_state::initial_runtime_state(
        &spec, &path, workspace, team_dir, team_key, transport.tmux_endpoint().as_deref(),
    );
    quick_start_transport::annotate_runtime_transport(&mut state, transport, workspace, None);
    state_projection::save_launched_team_state_for_key(workspace, &state, Some(team_key), None)?;
    launch_with_transport_in_workspace(workspace, &path, false, true, true, transport)
}

/// ---
/// purpose: 冷启全队的默认入口，按 spec 所在目录绑定 per-team tmux socket 后转 launch_with_transport
/// params:
///   spec_path: 已编译 spec 的路径，其父目录即 team 目录
///   dry_run: 只出路由与权限，不 spawn 也不落盘
///   auto_approve: 当前为 no-op
///   skip_profile_smoke: 当前为 no-op
/// returns: LaunchReport
/// errors: 透传 launch_with_transport 的错误
/// ---
///
/// `launch(spec_path, dry_run, auto_approve, skip_profile_smoke)`(`launch/core.py:29`)。
/// 冷启全队:路由 tasks、resolve 权限/危险审批门、session 冲突检查(冲突 →
/// `SessionConflict` 拒绝不 kill)、按 startup 顺序起每个 worker、捕获 session、开显示、
/// 写 state/team_state、attach leader receiver。
#[cfg(test)]
pub fn launch(
    spec_path: &Path,
    dry_run: bool,
    auto_approve: bool,
    skip_profile_smoke: bool,
) -> Result<LaunchReport, LifecycleError> {
    // CP-1: bind the spawn backend to the per-team socket (derived from the run workspace, the same
    // path the daemon/CLI derive from) so spawn + later has_session/inject/kill all hit one server.
    let team_dir = spec_path.parent().unwrap_or_else(|| Path::new("."));
    let transport = crate::tmux_backend::TmuxBackend::for_workspace(
        &crate::model::paths::team_workspace(team_dir)
            .unwrap_or_else(|_| team_dir.parent().unwrap_or(team_dir).to_path_buf()),
    );
    launch_with_transport(
        spec_path,
        dry_run,
        auto_approve,
        skip_profile_smoke,
        &transport,
    )
}

/// ---
/// purpose: 由 spec 路径推出 workspace，再转 launch_with_transport_in_workspace
/// params:
///   transport: 已绑定 team socket 的 transport
/// returns: LaunchReport
/// errors: 透传 launch_with_transport_in_workspace 的错误
/// ---
#[cfg(test)]
pub(crate) fn launch_with_transport(
    spec_path: &Path,
    dry_run: bool,
    auto_approve: bool,
    skip_profile_smoke: bool,
    transport: &dyn Transport,
) -> Result<LaunchReport, LifecycleError> {
    let team_dir = spec_path.parent().unwrap_or_else(|| Path::new("."));
    let workspace = crate::model::paths::team_workspace(team_dir)
        .unwrap_or_else(|_| team_dir.parent().unwrap_or(team_dir).to_path_buf());
    launch_with_transport_in_workspace(
        &workspace,
        spec_path,
        dry_run,
        auto_approve,
        skip_profile_smoke,
        transport,
    )
}

/// ---
/// purpose: 冷启全队的实体实现，编译 spec、检查 session 冲突、按序 spawn、落 state、出报告
/// params:
///   workspace: run workspace 根，事件与 state 都落在这里
///   spec_path: 已编译 spec 的路径
///   dry_run: 为真时不 spawn 不落盘，started 为空
///   auto_approve: 未使用
///   skip_profile_smoke: 未使用
/// returns: LaunchReport，其中 leader_receiver_attached 恒 false、session_capture_incomplete_agents 恒空
/// errors: spec 不存在或解析失败返回 Compile，tmux session 已存在返回 SessionConflict，spawn 与落 state 的错误透传
/// ---
pub fn launch_with_transport_in_workspace(
    workspace: &Path,
    spec_path: &Path,
    dry_run: bool,
    auto_approve: bool,
    skip_profile_smoke: bool,
    transport: &dyn Transport,
) -> Result<LaunchReport, LifecycleError> {
    let spawns = attempt::SpawnReceipts::for_launch();
    let _ = skip_profile_smoke;
    let _ = auto_approve;
    // Monotonic elapsed time for launch.phase telemetry.
    let phase_timer = crate::lifecycle::restart::RestartPhaseTimer::start();
    if !spec_path.exists() {
        return Err(LifecycleError::Compile(format!(
            "spec path not found: {}",
            spec_path.display()
        )));
    }
    let text = std::fs::read_to_string(spec_path)
        .map_err(|e| LifecycleError::Compile(format!("{}: {e}", spec_path.display())))?;
    let spec = yaml::loads(&text).map_err(|e| LifecycleError::Compile(e.to_string()))?;
    // 0.5.66 §3.2 跨 workspace 兼容警示:leader argv 带 bypass flag 但当前团队
    // 所有角色都未声明 dangerously_skip_permissions=true → 写 warning 事件不阻塞。
    // TODO(0.6.0): remove(0.6.0 彻底删源头 A 后此警示无意义)。
    emit_dangerous_flag_no_role_declared_warning(workspace, &spec);
    phase_timer.emit(
        workspace,
        "launch.phase",
        super::restart::LifecyclePhase::CompileSpec,
    );
    let session_name = spec_session_name(&spec);
    if !dry_run && transport_has_session(transport, &session_name) {
        return Err(LifecycleError::SessionConflict(format!(
            "tmux session already exists: {}",
            session_name.as_str()
        )));
    }
    if dry_run {
        for agent in spec_agent_values(&spec) {
            let args = crate::native_args::from_yaml(agent).map_err(LifecycleError::Provider)?;
            let provider = agent.get("provider").and_then(Value::as_str).unwrap_or("pi");
            if provider == "pi" {
                crate::pi_args::route(&args).map_err(LifecycleError::Provider)?;
            }
            #[cfg(unix)]
            if crate::contract_runtime::registry::declared(provider).is_some() {
                let seat = agent.get("id").and_then(Value::as_str).unwrap_or_default();
                crate::native_args::contract(provider, seat, workspace, &args).map_err(LifecycleError::Provider)?;
            }
        }
    }
    let routes = spec_routes(&spec);
    let (started, contract_started) = if dry_run {
        (Vec::new(), Vec::new())
    } else {
        phase_timer.emit(
            workspace,
            "launch.phase",
            super::restart::LifecyclePhase::SpawnAll,
        );
        let owner_team = identity::runtime_team_key_for_spec(spec_path, &spec, &session_name);
        // Quick start retains its own receipt for NewTeamAttempt::rollback.
        // A direct library launch has no outer cleanup owner.
        let standalone = std::rc::Rc::strong_count(&spawns) == 1;
        let mut receipts = spawns.borrow_mut();
        let mut waiting = Vec::new();
        let spawned = spawn_agents(
            workspace,
            spec_path,
            &spec,
            &session_name,
            transport,
            &mut receipts,
            &mut waiting,
        );
        let abort = |error| {
            if standalone {
                for pane in receipts.panes.iter().rev() {
                    let _ = transport.kill_pane(pane);
                }
            }
            error
        };
        let (mut started, contract_started) = spawned.map_err(abort)?;
        let generation = persist_spawn_agent_state(
            workspace,
            spec_path,
            &spec,
            &session_name,
            transport,
            &started,
            &waiting,
        )
        .map_err(abort)?;
        if !started.is_empty() {
            let released = (|| {
                transport
                    .set_session_owner_with_generation(
                        &session_name,
                        workspace,
                        &owner_team,
                        &generation,
                    )
                    .map_err(|e| LifecycleError::Transport(e.to_string()))?;
                for (worker, agent) in waiting.iter().zip(&started) {
                    #[cfg(unix)]
                    if let Some(rpc) = &worker.rpc {
                        rpc_worker::release(
                            workspace,
                            &owner_team,
                            agent.agent_id.as_str(),
                            &agent.target,
                            &rpc.marker,
                            &worker.channel,
                            transport,
                        )?;
                        continue;
                    }
                    transport
                        .publish_worker(&worker.channel)
                        .map_err(|e| LifecycleError::Transport(e.to_string()))?;
                }
                Ok(())
            })();
            if let Err(error) = released {
                let error = abort(error);
                if standalone {
                    state_projection::reconcile_windows(workspace, &owner_team, &mut started, &[])?;
                }
                return Err(error);
            }
            for (worker, agent) in waiting.into_iter().zip(&started) {
                let prompt_start = std::time::Instant::now();
                #[cfg(unix)]
                let terminal = worker.rpc.is_none();
                #[cfg(not(unix))]
                let terminal = true;
                if terminal {
                    let target = Target::Pane(PaneId::new(&agent.target));
                    if matches!(worker.provider, Provider::Claude | Provider::ClaudeCode) {
                        let (_, ready) =
                            crate::provider::worker_startup(worker.provider, transport, &target);
                        if !ready {
                            receipts.blocked.push(agent.agent_id.as_str().to_owned());
                        }
                    } else {
                        crate::provider::get_adapter(worker.provider)
                            .handle_startup_prompts(transport, &target, 30, 0.5);
                    }
                }
                super::restart::write_worker_spawn_timing_event(
                    workspace,
                    worker.worker_start.elapsed().as_millis() as u64,
                    agent.agent_id.as_str(),
                    &worker.raw_provider,
                    StartMode::Fresh,
                    if worker.opens_session {
                        "new-session"
                    } else {
                        "new-window"
                    },
                    worker.command_plan_ms,
                    worker.transport_spawn_ms,
                    worker.pane_verify_ms,
                    prompt_start.elapsed().as_millis() as u64,
                    "launch",
                );
            }
            let windows = transport.list_windows(&session_name).unwrap_or_default();
            // An empty sample alone is inconclusive. A vanished session has no windows.
            if !windows.is_empty() || matches!(transport.has_session(&session_name), Ok(false)) {
                state_projection::reconcile_windows(
                    workspace,
                    &owner_team,
                    &mut started,
                    &windows,
                )?;
            }
        }
        // A direct launch reports the failed rows. NewTeamAttempt must instead
        // roll back an empty team before the caller can report it as created.
        if !standalone
            && receipts.opened_session
            && started.is_empty()
            && contract_started.is_empty()
        {
            return Err(LifecycleError::RequirementUnmet(
                "spawn_failed: tmux window not present after spawn".into(),
            ));
        }
        (started, contract_started)
    };
    // 0.3.28 Step 1: topology invariant guard (warn-only during migration).
    // Logs each violation to stderr; never panics. Promoted to hard error at
    // Step 10 once Steps 2–9 have eliminated structural co-location.
    if !dry_run {
        if let Ok(state_for_check) = crate::state::persist::load_runtime_state(workspace) {
            let violations =
                crate::layout::sessions::assert_topology_invariants(&state_for_check, &spec);
            crate::layout::sessions::log_topology_violations(&violations);
        }
    }
    Ok(LaunchReport {
        session_name,
        started,
        contract_started,
        dry_run,
        tmux_endpoint: transport.tmux_endpoint(),
        routes,
        leader_receiver_attached: false,
        leader_bind_stage: None,
        leader_bind_reason: None,
        session_capture_incomplete_agents: Vec::new(),
    })
}

/// 0.5.66 §3.2 跨 workspace 升级警示(仅警示,不做行为决策)。
/// leader argv 含 bypass flag、但当前 spec 所有 agent 都未声明
/// `dangerously_skip_permissions=true` → 写 `dangerously_flag_present_but_no_role_declared`。
///
/// TODO(0.6.0): remove(0.6.0 删源头 A 后此警示无意义)。
fn emit_dangerous_flag_no_role_declared_warning(workspace: &Path, spec: &Value) {
    let mut pid = std::process::id();
    while let Some(parent) = crate::platform::argv::parent_pid(pid) {
        if parent <= 1 || parent == pid {
            break;
        }
        pid = parent;
        let Some(argv) = crate::platform::argv::argv_tokens(pid) else { continue };
        if crate::leader::provider_attribution::attribute_argv_provider(&argv).is_some() {
            emit_dangerous_flag_no_role_declared_warning_with_argv(workspace, spec, &argv);
            break;
        }
    }
}

/// 带显式 argv 的可测版。
fn emit_dangerous_flag_no_role_declared_warning_with_argv(
    workspace: &Path,
    spec: &Value,
    argv: &[String],
) {
    if crate::provider::bypass_flags::detect_bypass_flag_in_argv(argv).is_none() {
        return;
    }
    let any_role_declared = spec_agent_values(spec).iter().any(|agent| {
        matches!(
            agent.get("dangerously_skip_permissions"),
            Some(Value::Bool(true))
        )
    });
    if any_role_declared {
        return;
    }
    let _ = crate::event_log::EventLog::new(workspace).write(
        "dangerously_flag_present_but_no_role_declared",
        serde_json::json!({
            "message": "leader process carries a bypass flag but no role in this team declares \
                       dangerously_skip_permissions=true; bypass no longer inherits to workers \
                       (0.5.66 single-source). Declare the field per role to opt in.",
        }),
    );
}


mod attempt;
pub mod spawn;
pub(crate) use spawn::agent_id_spec_source_path;
pub(super) use spawn::*;

mod layout;
pub(super) use layout::*;
pub(crate) use layout::{
    adaptive_existing_placement_for_agent, adaptive_placement_for_agent,
    is_adaptive_layout_window_pub, state_uses_adaptive_layout, LayoutPlacement,
    ADAPTIVE_LAYOUT_MAX_PER_WINDOW,
};

mod state_projection;
use state_projection::{
    agent_id_to_pane_id, drop_bare_worker_seeded_owner, drop_foreign_seeded_owner,
    drop_unbound_top_level_owner, drop_worker_pane_seeded_owner, launched_worker_tmux_socket,
    merge_workspace_team_state_with_key, pane_pids_by_started_agent, persist_spawn_agent_state,
    preserve_existing_leader_topology, promote_launched_binding_from_team_entry,
    save_launched_team_state_for_key, seeded_pane_looks_like_worker,
    tmux_sockets_match_or_unknown,
};

mod leader_context;
pub(super) use leader_context::*;


mod agent_state;
pub(super) use agent_state::*;
pub(crate) use agent_state::{
    effective_approval_policy, persist_effective_approval_policy,
    persist_effective_approval_policy_from_agent,
};

mod mcp_config;
pub(super) use mcp_config::*;
pub(crate) use mcp_config::{
    point_native_mcp_config_at_file, resolve_mcp_config,
    write_worker_mcp_config_for_provider,
};

pub(crate) mod pi_mcp;
#[cfg(unix)]
pub(crate) mod rpc_worker;

pub(crate) fn run_pi_catalog_preflight(
    agents_dir: &std::path::Path,
    discover: &mut dyn FnMut(&str) -> Result<Vec<String>, ()>,
) -> Result<(), crate::lifecycle::LifecycleError> {
    crate::compiler::preflight_pi_models_in_team_with(agents_dir, discover).map_err(|error| {
        crate::lifecycle::LifecycleError::PiModelPreflight {
            requested: error.requested,
            candidates: error.candidates,
            action: error.action,
            not_ready: error.not_ready,
        }
    })
}

mod worker_env;
pub(super) use worker_env::*;
pub(crate) use worker_env::{
    apply_copilot_instructions_overlay, apply_profile_launch_env, auth_mode_env_value,
    fill_spawn_placeholders_full, persist_command_plan_state, spawn_timestamp,
};

mod identity;
pub(super) use identity::*;

// Read-only CLI surface facades; predicate bodies and launch behavior stay unchanged.
pub(crate) fn surface_has_runtime_team(state: &serde_json::Value, team: &str) -> bool {
    identity::runtime_state_has_quick_start_team(state, team)
}
pub(crate) fn surface_is_leader_bootstrap(state: &serde_json::Value) -> bool {
    identity::is_quick_start_leader_bootstrap(state)
}

// Test-only seam for the real leader producer -> unchanged bootstrap classifier.
#[cfg(test)]
pub(crate) fn quick_start_has_runtime_for_test(state: &serde_json::Value, team: &str) -> bool {
    identity::runtime_state_has_quick_start_team(state, team)
}
pub(crate) use identity::{
    extend_worker_env_unset_for_effort, provider_effort_event_if_dropped,
    provider_effort_event_if_dropped_json, provider_effort_event_payload,
    provider_effort_for_spawn, provider_effort_for_spawn_json, provider_effort_from_raw,
};

mod quick_start;
pub(super) use quick_start::*;
#[cfg(test)]
pub use quick_start::quick_start;
pub use quick_start::quick_start_in_workspace_with_backend;
#[cfg(test)]
pub(crate) use quick_start::{quick_start_in_workspace, quick_start_with_transport};
pub(crate) use quick_start::{
    quick_start_with_transport_in_workspace, resolve_fresh_caller, with_start_workspace,
};

mod quick_start_transport;
pub use quick_start_transport::annotate_runtime_transport;
pub(super) use quick_start_transport::*;
pub(crate) use quick_start_transport::{
    annotate_runtime_tmux_endpoint,
    configure_adaptive_pane_title, quick_start_tmux_backend, selected_tmux_socket_source,
};

pub mod readiness;
pub(super) use readiness::*;
pub use readiness::{
    classify_leader_binding, launched_team_receiver_is_attached, selected_team_leader_receiver,
    LeaderBindingClass,
};

mod add_agent;
pub(super) use add_agent::*;
pub use add_agent::add_agent;
pub(crate) use add_agent::{
    add_agent_with_transport, add_agent_with_transport_at_paths_locked,
    add_forked_agent_locked,
};

pub(crate) mod add_agent_state;
pub(super) use add_agent_state::*;

mod fork_agent;
pub(super) use fork_agent::*;
pub use fork_agent::fork_agent_with_transport;

mod fork_entry;
pub use fork_entry::fork_agent;

pub(crate) mod role_source;
pub(super) use role_source::*;

mod clone_agent;
pub use clone_agent::clone_agent;

mod ownership;
pub(super) use ownership::*;
pub(crate) use ownership::{ensure_owner_allowed_for_state, ensure_stop_owner_allowed_for_state};

pub mod spec_state;
pub(crate) use spec_state::{
    effective_runtime_config_for_worker_spawn, effective_runtime_config_for_worker_spawn_json,
};
use spec_state::{
    initial_runtime_state, override_spec_runtime_str, spec_agent_values,
    spec_routes, spec_session_name, spec_tasks_json, yaml_value_to_json,
};
pub(crate) use spec_state::{
    override_spec_session_name, override_spec_workspace, spec_agent_id_set, write_spec_atomic,
};
pub use spec_state::{
    seed_launched_owner_from_caller_with_provider_lookup, worker_session_name_pub,
};

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    // 0.5.66 §4.1 test_leader_flag_present_but_no_role_true_writes_warning_event:
    // leader argv 带 bypass flag + 无角色声明 true → 写 warning 事件。
    #[test]
    fn test_leader_flag_present_but_no_role_true_writes_warning_event() {
        let ws =
            std::env::temp_dir().join(format!("ta-bypass-warning-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let spec = yaml::loads(
            "version: 1\nteam: {}\nleader: {}\nagents:\n  - id: a\n    role: r\n    provider: fake\n    dangerously_skip_permissions: false\n",
        )
        .unwrap();
        let argv = vec![
            "team-agent".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ];
        emit_dangerous_flag_no_role_declared_warning_with_argv(&ws, &spec, &argv);
        let events = crate::event_log::EventLog::new(&ws).tail(0).unwrap();
        assert!(
            events.iter().any(|event| {
                event.get("event").and_then(serde_json::Value::as_str)
                    == Some("dangerously_flag_present_but_no_role_declared")
            }),
            "leader flag + no role declared must write the warning event; events={events:?}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    // 0.5.66 §4.1 同测试的反向:有角色声明 true → 不写 warning。
    #[test]
    fn test_leader_flag_present_but_role_declared_no_warning() {
        let ws = std::env::temp_dir().join(format!(
            "ta-bypass-warning-none-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let spec = yaml::loads(
            "version: 1\nteam: {}\nleader: {}\nagents:\n  - id: a\n    role: r\n    provider: fake\n    dangerously_skip_permissions: true\n",
        )
        .unwrap();
        let argv = vec![
            "team-agent".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ];
        emit_dangerous_flag_no_role_declared_warning_with_argv(&ws, &spec, &argv);
        let events = crate::event_log::EventLog::new(&ws).tail(0).unwrap();
        assert!(
            !events.iter().any(|event| {
                event.get("event").and_then(serde_json::Value::as_str)
                    == Some("dangerously_flag_present_but_no_role_declared")
            }),
            "role declared true must suppress the warning; events={events:?}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn team_agent_force_flag_does_not_look_like_bypass() {
        let ws =
            std::env::temp_dir().join(format!("ta-bypass-force-not-bypass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let spec = yaml::loads(
            "version: 1\nteam: {}\nleader: {}\nagents:\n  - id: a\n    role: r\n    provider: fake\n    dangerously_skip_permissions: false\n",
        )
        .unwrap();
        let argv = vec![
            "team-agent".to_string(),
            "remove-agent".to_string(),
            "x".to_string(),
            "--confirm".to_string(),
            "--force".to_string(),
        ];
        emit_dangerous_flag_no_role_declared_warning_with_argv(&ws, &spec, &argv);
        let events = crate::event_log::EventLog::new(&ws).tail(0).unwrap();
        assert!(
            !events.iter().any(|event| {
                event.get("event").and_then(serde_json::Value::as_str)
                    == Some("dangerously_flag_present_but_no_role_declared")
            }),
            "team-agent --force must not emit bypass warning; events={events:?}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }
}
