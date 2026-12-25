//! ---
//! purpose: restart 与 start 共用的底座，含 spawn 执行、transport 解析、state 标记与各类读取判定
//! contract:
//!   provides:
//!     - name: spawn_agent_window
//!       what: 为一个席位拼命令并在目标 session 里开窗或分格起进程
//!     - name: lifecycle_worker_tmux_backend_selection_for_state
//!       what: 按团队已持久化的 endpoint 解析 tmux 后端，非 tmux 状态直接拒绝
//!     - name: save_restart_projected_state
//!       what: 同步团队投影后经 repository 带写意图落盘
//!     - name: resume_backing_probe_for_agent
//!       what: 探测该席位的 resume 依据是否在盘上，并记下所有查过的路径
//!     - name: converge_missing_provider_sessions
//!       what: 有界等待会话捕获收敛，并逐轮写进度事件
//!     - name: mark_agent_stopped
//!       what: 把席位标记为已停并清掉 window 与 pane_id 字段
//!   depends:
//!     - crate::transport::Transport
//!     - crate::tmux_backend
//!     - crate::transport_factory
//!     - crate::provider
//!     - crate::session_capture
//!     - crate::state::projection
//!     - crate::state::repository
//!     - crate::state::persist
//!     - crate::coordinator::health
//!     - crate::event_log::EventLog
//!     - crate::lifecycle::launch
//!     - crate::lifecycle::profile_launch
//!     - crate::lifecycle::worker_command_context
//!     - crate::lifecycle::restart::selection
//! boundary:
//!   - 状态是 conpty 时 tmux 专用解析器直接报错，不静默降级到 tmux
//!   - 探测类判定失败一律倒向保守值，不把不确定当成存活
//!   - 清活动观测只删观测字段，不动生命周期与拓扑字段
//!   - 收敛与排空都是有界等待，不无限阻塞
//! maturity: wired
//! ---
use super::*;

#[derive(Clone)]
pub(super) struct SpawnedAgentWindow {
    pub spawn: crate::transport::SpawnResult,
    channel: String,
    cli_args: Vec<String>,
    #[cfg(unix)]
    rpc: Option<std::sync::Arc<crate::pi_rpc::Prepared>>,
    provider: Provider,
    pub spawned_at: String,
    pub plan: crate::provider::CommandPlan,
    pub profile_launch: crate::provider::ProviderProfileLaunch,
    pub layout_placement: Option<crate::lifecycle::launch::LayoutPlacement>,
    pub spawn_cwd: std::path::PathBuf,
    /// Actual configuration generated for this spawn, not inferred from old state.
    pub mcp_config_path: Option<std::path::PathBuf>,
    /// Persist the selected team on the seat, independent of the root projection.
    pub owner_team_id: Option<String>,
}

#[derive(Clone)]
pub(super) struct SameRoleCohortTarget {
    pub agent_id: String,
    pub window: String,
    pub expected_pane_id: Option<String>,
}

impl SameRoleCohortTarget {
/// ---
/// purpose: 构造一个同角色同批目标
/// params:
///   window: 该席位的窗口名
/// returns: 未带期望 pane 的目标
/// ---
    pub(super) fn new(agent_id: &AgentId, window: &str) -> Self {
        Self {
            agent_id: agent_id.as_str().to_string(),
            window: window.to_string(),
            expected_pane_id: None,
        }
    }

/// ---
/// purpose: 给目标补上期望的旧 pane
/// returns: 带期望 pane 的目标
/// ---
    pub(super) fn with_expected_pane_id(mut self, pane_id: Option<&str>) -> Self {
        self.expected_pane_id = pane_id.map(ToString::to_string);
        self
    }
}

/// ---
/// purpose: 判断该窗口是不是按席位命名的独立窗口
/// returns: 窗口名等于席位名且不是规范布局窗口时为 true
/// ---
pub(super) fn is_per_agent_cohort_window(window: &str, agent_id: &AgentId) -> bool {
    window == agent_id.as_str() && !crate::lifecycle::launch::is_adaptive_layout_window_pub(window)
}

/// ---
/// purpose: spawn 之前检查同角色同批是否已有残留
/// returns: 期望基数为 0；不满足时给出可读的拒绝说明，满足则 None
/// ---
pub(super) fn same_role_cohort_pre_spawn_error(
    transport: &dyn crate::transport::Transport,
    session_name: &SessionName,
    operation: &str,
    targets: &[SameRoleCohortTarget],
) -> Option<String> {
    same_role_cohort_error(transport, session_name, operation, targets, 0, true)
}

/// ---
/// purpose: spawn 之后检查同角色同批是否恰好只剩一个
/// returns: 期望基数为 1；不满足时给出可读的拒绝说明，满足则 None
/// ---
pub(super) fn same_role_cohort_exactly_one_error(
    transport: &dyn crate::transport::Transport,
    session_name: &SessionName,
    operation: &str,
    targets: &[SameRoleCohortTarget],
) -> Option<String> {
    same_role_cohort_error(transport, session_name, operation, targets, 1, false)
}
/// Refuse teardown or adoption of a protected carrier's containing pane.
pub(in crate::lifecycle) fn require_safe_carrier_targets(
    state: &serde_json::Value,
    transport: &dyn crate::transport::Transport,
    selected: impl Fn(&crate::transport::PaneInfo) -> bool,
) -> Result<(), LifecycleError> {
    let roots = crate::lifecycle::carrier::protected_roots(state, true);
    if roots.is_empty() { return Ok(()); }
    let panes = transport.list_targets()
        .map_err(|error| LifecycleError::Transport(error.to_string()))?;
    for pane in panes.iter().filter(|pane| selected(pane)) {
        let pid = pane.pane_pid.ok_or_else(|| LifecycleError::RequirementUnmet(
            format!("cannot retire pane {}: carrier PID is unreadable", pane.pane_id.as_str())))?;
        if let Some(detail) = crate::lifecycle::carrier::protected_target(pid, &roots) {
            return Err(LifecycleError::RequirementUnmet(format!(
                "cannot retire pane {}: protected carrier; {detail}", pane.pane_id.as_str())));
        }
    }
    Ok(())
}


/// ---
/// purpose: 杀掉这些目标记录的旧 pane
/// returns: 全部处理完返回空值；目标没有期望 pane 或该 pane 明确不存在时跳过
/// errors: 杀 pane 失败时返回带席位、窗口与 pane 的错误串
/// ---
pub(super) fn retire_expected_same_role_cohorts(
    workspace: &Path,
    transport: &dyn crate::transport::Transport,
    carrier_state: &serde_json::Value,
    operation: &str,
    targets: &[SameRoleCohortTarget],
) -> Result<(), String> {
    for target in targets {
        let Some(pane_id) = target.expected_pane_id.as_deref() else {
            continue;
        };
        let pane = crate::transport::PaneId::new(pane_id);
        if transport.has_pane(&pane).ok().flatten() == Some(false) {
            continue;
        }
        require_safe_carrier_targets(carrier_state, transport, |target| target.pane_id == pane)
            .map_err(|error| error.to_string())?;
        crate::kill_audit::kill_seat_target(workspace, transport, "restart.same_role_cohort",
            &crate::transport::Target::Pane(pane)).map_err(|error| {
            format!(
                "{operation} failed to retire old same-role cohort {}:window={}:pane={pane_id}: {error}",
                target.agent_id, target.window
            )
        })?;
    }
    Ok(())
}

fn same_role_cohort_error(
    transport: &dyn crate::transport::Transport,
    session_name: &SessionName,
    operation: &str,
    targets: &[SameRoleCohortTarget],
    expected_live: usize,
    expected_old_only: bool,
) -> Option<String> {
    let panes = match transport.list_targets() {
        Ok(panes) => panes,
        Err(error) => {
            return Some(format!(
                "{operation} refused: same-role cohort observation failed: {error}"
            ));
        }
    };
    let mut cardinality_proofs = Vec::new();
    let mut binding_proofs = Vec::new();
    let mut observation_proofs = Vec::new();
    for target in targets {
        let candidate_panes = panes
            .iter()
            .filter(|pane| pane.session.as_str() == session_name.as_str())
            .filter(|pane| {
                pane.window_name
                    .as_ref()
                    .is_some_and(|window| window.as_str() == target.window)
            })
            .collect::<Vec<_>>();
        let mut live_panes = Vec::new();
        for pane in candidate_panes {
            match transport.liveness(&pane.pane_id) {
                Ok(crate::transport::PaneLiveness::Live) => {
                    live_panes.push(pane.pane_id.as_str().to_string());
                }
                Ok(crate::transport::PaneLiveness::Dead) => {}
                Ok(crate::transport::PaneLiveness::Unknown) => {
                    observation_proofs.push(format!(
                        "{}:window={}:pane={}:liveness=unknown",
                        target.agent_id,
                        target.window,
                        pane.pane_id.as_str()
                    ));
                }
                Err(error) => observation_proofs.push(format!(
                    "{}:window={}:pane={}:liveness_error={error}",
                    target.agent_id,
                    target.window,
                    pane.pane_id.as_str()
                )),
            }
        }
        if live_panes.len() != expected_live {
            cardinality_proofs.push(format!(
                "{}:window={}:live_panes=[{}]",
                target.agent_id,
                target.window,
                live_panes.join(",")
            ));
        } else if !expected_old_only {
            let observed = live_panes.first().map(String::as_str);
            if target.expected_pane_id.as_deref() != observed {
                binding_proofs.push(format!(
                    "{}:window={}:expected_pane={}:observed_pane={}",
                    target.agent_id,
                    target.window,
                    target.expected_pane_id.as_deref().unwrap_or("<missing>"),
                    observed.unwrap_or("<missing>")
                ));
            }
        }
    }
    if !observation_proofs.is_empty() {
        return Some(format!(
            "{operation} refused: same-role cohort observation failed; {}",
            observation_proofs.join("; ")
        ));
    }
    if !binding_proofs.is_empty() {
        return Some(format!(
            "{operation} refused: spawn identity/binding mismatch; {}",
            binding_proofs.join("; ")
        ));
    }
    if !cardinality_proofs.is_empty() {
        return Some(format!(
            "{operation} refused: same-role cohort duplicate proof failed; {}",
            cardinality_proofs.join("; ")
        ));
    }
    None
}

/// ---
/// purpose: 为一个席位拼出命令并在目标 session 里起进程
/// params:
///   resume_session_id: 给出且该 provider 支持 resume 时按 resume 起，否则丢弃它全新起
///   into_existing_session: 目标 session 已存在时开新窗口，否则新建 session
///   layout_placement: 有布局位置时按布局开窗或分格
///   spawn_cwd_override: 覆盖工作目录
///   owner_team_id_override: 选中团队的规范键，缺省时退回席位行与顶层活跃键
/// returns: spawn 结果、时间戳、命令计划、profile 启动参数、布局位置与实际使用的 owner team
/// errors: 命令拼装、profile 准备或 transport spawn 失败时返回 LifecycleError
/// ---
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_agent_window(
    workspace: &Path,
    session_name: &SessionName,
    agent_id: &AgentId,
    agent: &serde_json::Value,
    resume_session_id: Option<&SessionId>,
    into_existing_session: bool,
    transport: &dyn crate::transport::Transport,
    safety: Option<&DangerousApproval>,
    layout_placement: Option<&crate::lifecycle::launch::LayoutPlacement>,
    spawn_cwd_override: Option<&Path>,
    tmux_endpoint_source: Option<&str>,
    // Pin the selected team before resolving the seat's configuration.
    owner_team_id_override: Option<&str>,
) -> Result<SpawnedAgentWindow, LifecycleError> {
    // Refuse retired workers before any MCP file, profile or pane side effect.
    #[cfg(unix)]
    if let Some(error) = crate::provider::wire::legacy_grok_spawn_error(agent) {
        return Err(LifecycleError::Provider(error.into()));
    }
    if let Some(retired) = agent
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| crate::provider::wire::is_retired_provider(provider))
    {
        return Err(LifecycleError::Provider(
            crate::provider::wire::retired_provider_error(retired).into(),
        ));
    }
    let provider = agent_provider(agent);
    let cli_args = crate::pi_args::from_row(agent).map_err(LifecycleError::Provider)?;
    let relay = crate::pi_args::worker_relay(&cli_args, agent).map_err(LifecycleError::Provider)?;
    let auth_mode = agent_auth_mode(agent);
    let model = agent.get("model").and_then(|v| v.as_str());
    let adapter = crate::provider::get_adapter(provider);
    let resume_session_id = if adapter.caps().resume {
        resume_session_id
    } else {
        None
    };
    let fork_parent = agent
        .get(crate::lifecycle::launch::add_agent_state::FORK_PARENT_SESSION_ID)
        .and_then(serde_json::Value::as_str)
        .filter(|parent| !parent.is_empty())
        .map(SessionId::new);
    // Contract C / F6.4: thread compiled role/tools/MCP context through restart as well —
    // a restarted worker must come back up with the SAME callable MCP capability + role
    // prompt as a fresh launch, else `report_result` becomes unreachable after every restart.
    if safety.is_none() {
        crate::lifecycle::launch::effective_runtime_config_for_worker_spawn_json(agent, provider)?;
    }
    let command_agent = crate::lifecycle::worker_command_context::WorkerCommandAgent::from_json(
        agent,
        Some(agent_id.as_str()),
        provider,
    )?;
    let system_prompt =
        crate::lifecycle::worker_command_context::compile_worker_system_prompt(&command_agent)?;
    // owner_team_id resolution priority (Issue 2 fix):
    //   1. caller's explicit override (restart paths pass `selected.team_key`)
    //   2. agent row's persisted `owner_team_id` (set by prior launch/restart)
    //   3. top-level `active_team_key` (legacy fallback for add-agent etc.)
    // The worker's team is recorded on its seat, not in the process environment.
    let state_for_team =
        crate::state::persist::load_runtime_state(workspace).unwrap_or(serde_json::json!({}));
    let team_id = owner_team_id_override
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            agent
                .get("owner_team_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            let key =
                crate::messaging::leader_receiver::active_team_key(workspace, &state_for_team);
            (!key.is_empty()).then_some(key)
        });
    let mcp_config = adapter
        .mcp_config(auth_mode)
        .map_err(|e| LifecycleError::Provider(e.to_string()))?;
    let mcp_config = crate::lifecycle::launch::resolve_mcp_config(
        mcp_config,
        workspace,
        agent_id.as_str(),
        team_id.as_deref().unwrap_or(""),
    );
    // Pi uses its extension for tool registration, but its handshake still
    // needs the same per-seat config as a cold launch for image verification.
    let mcp_config_path = crate::lifecycle::launch::write_worker_mcp_config_for_provider(
        workspace,
        team_id.as_deref().unwrap_or("current"),
        agent_id.as_str(),
        &mcp_config,
        Some(provider),
    )?;
    let profile_launch =
        crate::lifecycle::profile_launch::prepare_provider_profile_launch_from_json(
            workspace,
            agent_id.as_str(),
            agent,
            Some(&mcp_config),
        )?;
    let command_model = profile_launch.command_overrides.model.as_deref().or(model);
    // 0.4.x provider effort MVP: restart/resume preserves effort from the
    // persisted agent JSON (state's agent["effort"] field, set by launch).
    let restart_effort = crate::lifecycle::launch::provider_effort_for_spawn_json(agent, provider)?;
    if let Some(event_value) = crate::lifecycle::launch::provider_effort_event_if_dropped_json(
        agent,
        provider,
        agent_id.as_str(),
    ) {
        let _ = crate::event_log::EventLog::new(workspace)
            .write("provider.effort_unsupported", event_value);
    }
    let context = crate::provider::ProviderCommandContext {
        auth_mode,
        mcp_config: Some(&mcp_config),
        system_prompt: Some(system_prompt.as_str()),
        model: command_model,
        dangerously_skip_permissions: agent
            .get("dangerously_skip_permissions")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        profile_launch: Some(&profile_launch),
        agent_id_hint: Some(agent_id.as_str()),
        effort: restart_effort,
    };
    let pi_spawn_cwd = (provider == crate::provider::Provider::Pi)
        .then(|| {
            agent
                .get("spawn_cwd")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
        })
        .flatten();
    let spawn_cwd = spawn_cwd_override
        .or(pi_spawn_cwd.as_deref())
        .unwrap_or(workspace);
    let mut plan = if provider == crate::provider::Provider::Pi {
        let request = crate::lifecycle::launch::pi_mcp::PiMaterializeRequest {
            workspace,
            team_id: team_id.as_deref().unwrap_or(""),
            agent_id: agent_id.as_str(),
            model: command_model,
            effort: restart_effort,
            system_prompt: &system_prompt,
            team_mcp_tools: &["send_message", "report_result", "get_team_status"],
            mcp_config: &mcp_config,
            session_scope: crate::lifecycle::launch::pi_mcp::PiSessionScope::Isolated,
            session_dir: resume_session_id
                .and_then(|_| agent.get("claude_projects_root").and_then(serde_json::Value::as_str))
                .map(Path::new),
        };
        match resume_session_id {
            Some(session_id) => {
                let rollout_path = agent_rollout_path(agent).ok_or_else(|| {
                    LifecycleError::RequirementUnmet(
                        "Pi resume requires the persisted exact session path".to_string(),
                    )
                })?;
                if cli_args.is_empty() {
                    crate::lifecycle::launch::pi_mcp::materialize_pi_resume_plan(
                        request,
                        session_id,
                        rollout_path.as_path(),
                        spawn_cwd,
                    )
                } else {
                    crate::lifecycle::launch::pi_mcp::materialize_pi_resume_plan_with_args(
                        request,
                        session_id,
                        rollout_path.as_path(),
                        spawn_cwd,
                        &cli_args,
                        relay,
                    )
                }
            }
            None if cli_args.is_empty() => {
                crate::lifecycle::launch::pi_mcp::materialize_pi_plan(request)
            }
            None => {
                crate::lifecycle::launch::pi_mcp::materialize_pi_plan_with_args(request, &cli_args, relay)
            }
        }
        .map_err(|e| LifecycleError::Provider(e.to_string()))?
    } else {
        match (resume_session_id, fork_parent.as_ref()) {
            (Some(session_id), _) => adapter.build_resume_command_plan(Some(session_id), context),
            (None, Some(parent)) => adapter.fork_plan(Some(parent), context),
            (None, None) => adapter.build_command_plan(context),
        }
        .map_err(|e| LifecycleError::Provider(e.to_string()))?
    };
    if !plan.managed_mcp_config && !profile_launch.managed_mcp_config {
        crate::lifecycle::launch::point_native_mcp_config_at_file(
            &mut plan.argv,
            provider,
            &mcp_config_path,
        );
    }
    let managed_end = plan.argv.len() - cli_args.len();
    crate::lifecycle::launch::fill_spawn_placeholders_full(
        &mut plan.argv[..managed_end],
        workspace,
        agent_id.as_str(),
        team_id.as_deref(),
    );
    let window = layout_placement
        .map(|placement| placement.layout_window.clone())
        .unwrap_or_else(|| WindowName::new(agent_id.as_str()));
    let mut env = crate::layout::worker_env::worker_spawn_env(
        std::env::vars(),
        workspace,
        agent_id.as_str(),
        team_id.as_deref(),
        Some(crate::lifecycle::launch::auth_mode_env_value(auth_mode)),
    );
    crate::lifecycle::launch::apply_profile_launch_env(&mut env, &profile_launch);

    if provider == crate::provider::Provider::Copilot {
        crate::lifecycle::launch::apply_copilot_instructions_overlay(
            workspace,
            agent_id.as_str(),
            &system_prompt,
            &mut env,
        )?;
    }
    // Non-Pi spawn cwd is override-or-workspace (E56: ignore drifted state
    // `.team/runtime/<team_key>/`). Pi resume uses captured agent.spawn_cwd
    // already resolved above so exact-path header checks match capture.
    // 0.4.x provider effort MVP step 9: scrub CLAUDE_EFFORT for Claude
    // worker spawn so a parent shell env cannot silently override the
    // framework's effort decision.
    let mut env_unset = crate::layout::worker_env::isolate_worker_spawn_env(
        provider,
        &mut env,
        crate::lifecycle::launch::extend_worker_env_unset_for_effort(
            profile_launch.env_unset.iter().cloned().collect(),
            provider,
            restart_effort.is_some(),
        ),
    );
    // Apply this owned fork policy after inherited Claude identity is scrubbed.
    if resume_session_id.is_none()
        && fork_parent.is_some()
        && matches!(
            provider,
            crate::provider::Provider::Claude | crate::provider::Provider::ClaudeCode
        )
    {
        // A fork keeps the whole parent history: a new seat never stops on
        // Claude's stale-resume "summary or full session" modal.
        const THRESHOLD: &str = "CLAUDE_CODE_RESUME_THRESHOLD_MINUTES";
        env_unset.retain(|key| key != THRESHOLD);
        env.insert(THRESHOLD.into(), "1000000000".into());
    }

    if cli_args.is_empty() {
        crate::provider::argv_route::apply(provider, &mut plan.argv)
            .map_err(|error| LifecycleError::Provider(error.to_string()))?;
    }
    #[cfg(unix)]
    let rpc = crate::lifecycle::launch::rpc_worker::stage(
        workspace,
        team_id.as_deref().unwrap_or_default(),
        agent_id.as_str(),
        relay,
        &mut plan.argv,
    )?;
    #[cfg(not(unix))]
    if crate::pi_args::validate(&cli_args).map_err(LifecycleError::Provider)? {
        return Err(LifecycleError::Provider("Pi RPC requires Unix".into()));
    }

    // 0.4.6 Stage 2: write actual spawn plan event BEFORE invoking the
    // transport spawn. Mirrors `launch.rs:359-380` (the reference impl)
    // so reset/start/restart fresh produces the same truth source as
    // quick-start. Any "argv had --session-id but didn't take effect"
    // failure can now be diagnosed from events.jsonl — the recorded
    // expected_session_id == state._pending_session_id (after
    // mark_agent_started persists the same plan tuple).
    let spawned_at = crate::lifecycle::launch::spawn_timestamp();
    {
        let session_id_in_argv = plan
            .argv
            .iter()
            .position(|a| a == "--session-id")
            .and_then(|i| plan.argv.get(i + 1))
            .cloned();
        let env_overlay_keys: Vec<&String> = env.keys().collect();
        let tmux_start_mode_pre_spawn =
            predict_tmux_start_mode(layout_placement, into_existing_session);
        let spawn_epoch = state_spawn_epoch_for_agent(workspace, agent_id);
        let tmux_endpoint = transport.tmux_endpoint();
        let event_log = crate::event_log::EventLog::new(workspace);
        let _ = event_log.write(
            crate::event_log::PROVIDER_WORKER_SPAWN_ARGV,
            crate::event_log::provider_worker_spawn_argv_fields(serde_json::json!({
                "agent_id": agent_id.as_str(),
                "provider": provider,
                "argv": plan.argv,
                "session_id_in_argv": session_id_in_argv,
                "expected_session_id": plan.expected_session_id.as_ref().map(|s| s.as_str()),
                "spawn_cwd": spawn_cwd.to_string_lossy(),
                "env_overlay_keys": env_overlay_keys,
                "env_unset": env_unset,
                "tmux_start_mode": tmux_start_mode_pre_spawn,
                "spawn_epoch": spawn_epoch,
                "spawned_at": spawned_at.as_str(),
                "source": "restart",
                "tmux_endpoint": tmux_endpoint,
                "tmux_endpoint_source": tmux_endpoint_source.unwrap_or("transport"),
            })),
        );
    }

    // 0.5.39 Slice 2 (tmux-server-death-locate §7 Slice 2): route the
    // primary worker spawn through the worker shell wrapper so provider
    // exit leaves the pane at an inert sh tail with an explicit exit marker
    // instead of collapsing the pane into `[exited]`. The inert tail does
    // not read pane stdin. The split path stays
    // on plain spawn_split — split panes are display overlays, not the
    // primary worker process.
    let provider_label = crate::provider::wire::command_name(provider);
    let channel = plan
        .pi_editor_generation
        .clone()
        .unwrap_or_else(crate::provider::adapter::next_session_token);
    let argv = transport.stage_worker(&plan.argv, Some(&channel));
    let result = if let Some(placement) = layout_placement {
        if placement.starts_window {
            if into_existing_session {
                transport.spawn_into_with_worker_shell_wrapper(
                    session_name,
                    &window,
                    &argv,
                    spawn_cwd,
                    &env,
                    &env_unset,
                    provider_label,
                )
            } else {
                transport.spawn_first_with_worker_shell_wrapper(
                    session_name,
                    &window,
                    &argv,
                    spawn_cwd,
                    &env,
                    &env_unset,
                    provider_label,
                )
            }
        } else if !window_present_in_live(transport, session_name, &window)
            || !crate::lifecycle::launch::is_adaptive_layout_window_pub(window.as_str())
        {
            // E43 Fix C + E45 (0.3.24 bug#3 → bug#4): never split into a
            // window that either does not exist on live tmux OR is a
            // per-agent window (`developer`, `architect`, ...) that the
            // upstream placement guards should have refused. This is the
            // defence-in-depth layer; the primary fix is in
            // `adaptive_placement_for_agent` / `adaptive_existing_placement_for_agent`,
            // but a placement built from stale `pane_index>0` state can
            // still ask to split a per-agent window — and the macmini repro
            // showed split-window -t :developer would otherwise succeed and
            // hijack the developer worker's pane. Downgrade to spawn_into
            // (new window named after agent_id) — canonical per-agent
            // fallback the existing 7 workers use.
            transport.spawn_into_with_worker_shell_wrapper(
                session_name,
                &WindowName::new(agent_id.as_str()),
                &argv,
                spawn_cwd,
                &env,
                &env_unset,
                provider_label,
            )
        } else {
            // 0.3.28 Step 8: spawn_split must only fire from the display
            // overlay path. Warn-only here; Step 9 promotes to hard fail.
            crate::layout::overlay::assert_overlay_call_site(session_name, &window);
            transport.spawn_split_with_env_unset(
                session_name,
                &window,
                &argv,
                spawn_cwd,
                &env,
                &env_unset,
            )
        }
    } else if into_existing_session {
        transport.spawn_into_with_worker_shell_wrapper(
            session_name,
            &window,
            &argv,
            spawn_cwd,
            &env,
            &env_unset,
            provider_label,
        )
    } else {
        transport.spawn_first_with_worker_shell_wrapper(
            session_name,
            &window,
            &argv,
            spawn_cwd,
            &env,
            &env_unset,
            provider_label,
        )
    };
    let spawn = result.map_err(|e| LifecycleError::Transport(e.to_string()))?;
    if layout_placement.is_some() {
        crate::lifecycle::launch::configure_adaptive_pane_title(
            workspace,
            transport,
            session_name,
            &window,
            &spawn.pane_id,
            agent_id.as_str(),
        );
    }
    Ok(SpawnedAgentWindow {
        spawn,
        cli_args,
        #[cfg(unix)]
        rpc,
        channel,
        provider,
        spawned_at,
        plan,
        profile_launch,
        layout_placement: layout_placement.cloned(),
        spawn_cwd: spawn_cwd.to_path_buf(),
        mcp_config_path: Some(mcp_config_path),
        owner_team_id: team_id,
    })
}

/// A provider needs its own published identity before startup. Keep the
/// rollback receipts separate from the list of workers that pass readiness:
/// a failed or discarded worker may already own both projections.
pub(super) struct RestartBatch {
    pub(super) original: serde_json::Value,
    pub(super) deferred: bool,
    pub(super) blocked: Vec<crate::model::ids::AgentId>,
    published: Vec<PublishedSeat>,
}

struct PublishedSeat {
    id: String,
    instance: String,
    previous: Option<crate::station::seat_store::SeatManifest>,
}

impl RestartBatch {
    pub(super) fn new(original: serde_json::Value, deferred: bool) -> Self {
        Self {
            original,
            deferred,
            blocked: Vec::new(),
            published: Vec::new(),
        }
    }

    pub(super) fn publish(
        &mut self,
        workspace: &Path,
        state: &mut serde_json::Value,
        team: &str,
        id: &str,
        fresh: bool,
        spawn: &SpawnedAgentWindow,
    ) -> Result<(), LifecycleError> {
        let previous = crate::station::projection::target(workspace, team, id)
            .map_err(LifecycleError::StatePersist)?;
        #[cfg(unix)]
        if spawn.rpc.is_some() || crate::pi_rpc::selected(&self.original["agents"][id]) {
            let current = crate::direct_delivery::directory(workspace, Some(team))
                .map_err(LifecycleError::StatePersist)?;
            let old = &self.original["agents"][id];
            let now = &current.state["agents"][id];
            if [
                "station_instance_id",
                "pi_rpc",
                "pane_id",
                "pane_birth_identity",
                "explicit_stop",
            ]
            .iter()
            .any(|&key| now[key] != old[key])
            {
                return Err(LifecycleError::StatePersist(format!(
                    "seat changed before publication: {team}/{id}"
                )));
            }
        }
        let ids = [id];
        let saved = save_restart_projected_state_with_capture_backfill_skip(
            workspace,
            state,
            team,
            if fresh { &ids } else { &[] },
            &ids,
        );
        // The manifest is published first, even if the runtime save fails.
        // A rejected CAS returns the winner's row, which we must never undo.
        let row = &state["agents"][id];
        if row["pane_id"].as_str() != Some(spawn.spawn.pane_id.as_str())
            || row["spawned_at"] != spawn.spawned_at
        {
            return Err(LifecycleError::StatePersist(format!(
                "seat publication conflict for {team}/{id}"
            )));
        }
        if let Some(instance) = row["station_instance_id"].as_str() {
            self.published.push(PublishedSeat {
                id: id.to_string(),
                instance: instance.to_string(),
                previous,
            });
        }
        saved
    }

    pub(super) fn rollback(
        &self,
        workspace: &Path,
        team_key: &str,
        keep: &[RestartedAgent],
    ) -> Result<bool, LifecycleError> {
        use crate::state::repository::{StateRepository, StateWriteIntent};
        let mut ids = Vec::new();
        for seat in &self.published {
            if keep.iter().any(|a| a.agent_id.as_str() == seat.id) {
                continue;
            }
            seat.restore(workspace, team_key)
                .map_err(LifecycleError::StatePersist)?;
            ids.push(seat.id.as_str());
        }
        if ids.is_empty() {
            return Ok(false);
        }
        // One bounded write restores the complete rows and the exact optional
        // generation. Never backfill captures from a rejected replacement.
        let mut conflict = false;
        StateRepository::new(workspace)
            .commit(
                StateWriteIntent::RestartTeam {
                    team_key,
                    topology_authority_agent_ids: &ids,
                    skip_capture_backfill_agent_ids: &ids,
                },
                |current| {
                    for &id in &ids {
                        let now = &current["agents"][id]["station_instance_id"];
                        if now != &self.original["agents"][id]["station_instance_id"]
                            && !self
                                .published
                                .iter()
                                .any(|s| s.id == id && now.as_str() == Some(s.instance.as_str()))
                        {
                            conflict = true;
                            continue;
                        }
                        current["agents"][id] = self.original["agents"][id].clone();
                    }
                    if keep.is_empty() && !conflict {
                        if let Some(value) = self.original.get("generation") {
                            current["generation"] = value.clone();
                        } else if let Some(obj) = current.as_object_mut() {
                            obj.remove("generation");
                        }
                    }
                    sync_restart_team_projections(current, team_key);
                },
            )
            .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
        if conflict {
            return Err(LifecycleError::StatePersist(
                "seat changed during restart rollback".into(),
            ));
        }
        Ok(true)
    }
}

impl PublishedSeat {
    fn restore(&self, workspace: &Path, team: &str) -> Result<(), String> {
        // Reuse the held lifecycle seat lock. Re-projecting the old row as a
        // new spawn would mint another instance and advance its generation.
        let conflict = || format!("seat changed during restart rollback: {team}/{}", self.id);
        let Some(current) = crate::station::projection::target(workspace, team, &self.id)? else {
            return self.previous.is_none().then_some(()).ok_or_else(conflict);
        };
        let store = crate::station::seat_store::SeatStore::new(workspace, current.scope)?;
        let lock = store.lock()?;
        let current = lock.read()?.ok_or_else(conflict)?;
        if current.instance_id != self.instance {
            if self
                .previous
                .as_ref()
                .is_some_and(|old| old.instance_id == current.instance_id)
            {
                return Ok(());
            }
            return Err(conflict());
        }
        if let Some(previous) = &self.previous {
            lock.publish(previous)
        } else {
            // A legacy seat may have had no manifest before this attempt.
            std::fs::remove_file(store.path()).map_err(|e| e.to_string())
        }
    }
}

impl SpawnedAgentWindow {
    pub(super) fn persist_plan(&self, row: &mut serde_json::Map<String, serde_json::Value>) {
        row.remove("pi_rpc");
        row.remove("cli_args");
        if !self.cli_args.is_empty() {
            row.insert("cli_args".into(), serde_json::json!(self.cli_args));
        }
        #[cfg(unix)]
        if let Some(rpc) = &self.rpc {
            row.insert("pi_rpc".into(), serde_json::json!(rpc.marker));
            row.remove("expected_session_id");
            row.remove("_pending_session_id");
        }
        crate::lifecycle::launch::persist_command_plan_state(row, &self.plan, &self.profile_launch);
    }

    /// A newer seat may have won the publication CAS. Never release a provider
    /// unless both the runtime projection and the seat point at this attempt.
    pub(super) fn release(
        &self,
        workspace: &Path,
        team: &str,
        id: &AgentId,
        transport: &dyn crate::transport::Transport,
    ) -> Result<(), LifecycleError> {
        let published =
            crate::state::projection::resolve_runtime_team_scope_readonly(workspace, Some(team))
                .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
        let row = &published.state["agents"][id.as_str()];
        let seat = crate::station::projection::target(workspace, team, id.as_str())
            .map_err(LifecycleError::StatePersist)?;
        if row["pane_id"].as_str() != Some(self.spawn.pane_id.as_str())
            || row["spawned_at"] != self.spawned_at
            || row["explicit_stop"] == true
            || !seat.is_some_and(|s| {
                s.phase == "ready"
                    && row["station_instance_id"] == s.instance_id
                    && s.endpoint.as_ref().is_some_and(|e| {
                        e["pane_id"] == row["pane_id"]
                            && e["pane_pid"] == row["pane_pid"]
                            && e["pane_birth_identity"] == row["pane_birth_identity"]
                    })
            })
        {
            return Err(LifecycleError::StatePersist(format!(
                "seat publication conflict for {team}/{id}: spawned pane was not committed"
            )));
        }
        #[cfg(unix)]
        if let Some(rpc) = &self.rpc {
            return crate::lifecycle::launch::rpc_worker::release(
                workspace,
                team,
                id.as_str(),
                self.spawn.pane_id.as_str(),
                &rpc.marker,
                &self.channel,
                transport,
            );
        }
        transport
            .publish_worker(&self.channel)
            .map_err(|error| LifecycleError::Transport(error.to_string()))
    }

    pub(super) fn startup_prompts(
        &self,
        transport: &dyn crate::transport::Transport,
    ) -> Result<(u64, bool), LifecycleError> {
        let start = std::time::Instant::now();
        #[cfg(unix)]
        if self.rpc.is_some() {
            return Ok((0, true));
        }
        let (prompt, ready) = crate::provider::worker_startup(
            self.provider,
            transport,
            &crate::transport::Target::Pane(self.spawn.pane_id.clone()),
        );
        if let Some(error) = prompt
            .capture_error
            .filter(|e| is_structural_startup_prompt_error(e))
        {
            return Err(LifecycleError::Transport(format!(
                "startup prompt structural failure for {}:{} pane {}: {error}",
                self.spawn.session.as_str(),
                self.spawn.window.as_str(),
                self.spawn.pane_id.as_str(),
            )));
        }
        Ok((start.elapsed().as_millis() as u64, ready))
    }
}

fn is_structural_startup_prompt_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "can't find window",
        "can't find pane",
        "cannot find window",
        "cannot find pane",
        "target not found",
        "no such pane",
        "window disappeared",
        "pane not owned",
        "not owned by requested",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// ---
/// purpose: 用 spec 里的同名 agent 补回 state 席位行缺的命令上下文字段
/// returns: 合并后的席位行；spec 读不到或找不到该 agent 时原样返回
/// ---
pub(super) fn rehydrate_agent_command_context_from_spec(
    spec_workspace: &Path,
    agent_id: &AgentId,
    agent: &serde_json::Value,
) -> serde_json::Value {
    let Ok(spec) = load_team_spec(spec_workspace) else {
        return agent.clone();
    };
    let Some(spec_agent) = find_spec_agent(&spec, agent_id) else {
        return agent.clone();
    };
    merge_command_context_fields(agent, spec_agent)
}

fn merge_command_context_fields(
    agent: &serde_json::Value,
    spec_agent: &YamlValue,
) -> serde_json::Value {
    let mut merged = agent.clone();
    let Some(obj) = merged.as_object_mut() else {
        return merged;
    };
    obj.remove("cli_args");
    for field in [
        "cli_args",
        "role",
        "system_prompt",
        "output_contract",
        "provider",
        "model",
        "auth_mode",
        "effort",
        "profile",
        // 0.5.66 bypass 单源:rehydrate 同步合入,restart 的 safety 构造读到新值。
        "dangerously_skip_permissions",
    ] {
        if let Some(value) = spec_agent.get(field).and_then(yaml_value_to_json) {
            obj.insert(field.to_string(), value);
        }
    }
    merged
}

fn yaml_value_to_json(value: &YamlValue) -> Option<serde_json::Value> {
    match value {
        YamlValue::Null => Some(serde_json::Value::Null),
        YamlValue::Bool(value) => Some(serde_json::json!(value)),
        YamlValue::Int(value) => Some(serde_json::json!(value)),
        YamlValue::Float(value) => Some(serde_json::json!(value)),
        YamlValue::Str(value) => Some(serde_json::json!(value)),
        YamlValue::List(items) => Some(serde_json::Value::Array(
            items.iter().filter_map(yaml_value_to_json).collect(),
        )),
        YamlValue::Map(items) => {
            let mut map = serde_json::Map::new();
            for (key, value) in items {
                if let Some(value) = yaml_value_to_json(value) {
                    map.insert(key.clone(), value);
                }
            }
            Some(serde_json::Value::Object(map))
        }
    }
}

/// E43 Fix C helper (0.3.24 bug#3): probe live tmux for a window's existence
/// before issuing `split-window -t :<window>`. Uses `list_windows` first
/// (cheaper, authoritative when present); falls back to `list_targets` so
/// transports that don't seed `windows` directly still surface real entries.
fn window_present_in_live(
    transport: &dyn crate::transport::Transport,
    session: &SessionName,
    window: &WindowName,
) -> bool {
    if let Ok(windows) = transport.list_windows(session) {
        if windows.iter().any(|w| w.as_str() == window.as_str()) {
            return true;
        }
    }
    if let Ok(targets) = transport.list_targets() {
        if targets.iter().any(|t| {
            t.session.as_str() == session.as_str()
                && t.window_name
                    .as_ref()
                    .is_some_and(|n| n.as_str() == window.as_str())
        }) {
            return true;
        }
    }
    false
}

/// ---
/// purpose: 按团队持久化的 tmux endpoint 解析出后端，让 restart、add 与 fork 落在同一 socket
/// params:
///   team: 目标团队，None 时按唯一性选
/// returns: 绑定到该 endpoint 的 tmux 后端；冷 workspace 无持久 endpoint 时退到按 workspace 派生
/// errors: 团队目标歧义或未解析返回 TeamSelect；state 声明后端是 conpty 时也返回 TeamSelect 拒绝，不降级
/// ---
/// State-aware tmux backend resolver. Reads the team's persisted
/// `tmux_endpoint` (set at `team-agent launch` time and shared across
/// restart/add-agent/fork-agent) and constructs a TmuxBackend on THAT socket,
/// so add-agent / fork-agent / restart all spawn into the SAME tmux socket
/// the live team already runs on.
///
/// First-agent / cold workspace (no persisted endpoint) safely falls back to
/// `TmuxBackend::for_workspace(run_workspace)` — the canonical workspace-hash
/// socket. No panic, no None.
///
/// **Exposed `pub(crate)` for `lifecycle::launch::add_agent` / `fork_agent`
/// (`0.3.24 add-agent socket drift fix`). Previously `pub(super)` and shared
/// only within `lifecycle::restart`. Sharing the resolver across the lifecycle
/// module is the correct ownership: restart/add/fork all need the SAME socket
/// the live team uses, and duplicating the lookup invited drift.**
/// 0.5.x Phase 1d Batch 1: this legacy resolver stays tmux-only. It
/// still returns a concrete `TmuxBackend` because the 6 caller sites
/// (rebuild/agent/remove/launch) currently call `TmuxBackend`-specific
/// methods (`.tmux_endpoint()`, `.for_workspace()`, etc.). But it now
/// routes through the factory so its **selection semantics** match
/// the new `lifecycle_worker_transport_for_selected_state` API:
///
/// - If `state.transport.kind` is `"conpty"`, this legacy tmux-typed
///   resolver **fails-closed** with `TransportBackendKindMismatch`
///   rather than silently returning a tmux backend that would
///   spawn/inject into the wrong pane universe. That satisfies CR C-1
///   fail-closed while the migration of caller sites to the generic
///   `_transport_for_selected_state` API completes.
/// - Otherwise (default/legacy tmux endpoint), behavior is preserved
///   byte-for-byte through
///   `tmux_backend_for_runtime_state_or_workspace`.
#[cfg(test)]
pub(crate) fn lifecycle_worker_tmux_backend_for_selected_state(
    run_workspace: &Path,
    team: Option<&str>,
) -> Result<crate::tmux_backend::TmuxBackend, LifecycleError> {
    let (state, refusal) = crate::state::projection::resolve_team_scoped_state(run_workspace, team)
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    if let Some(refusal) = refusal {
        let reason = refusal
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("team_target_unresolved");
        let detail = refusal
            .get("error")
            .or_else(|| refusal.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return Err(LifecycleError::TeamSelect(format!("{reason}: {detail}")));
    }
    // CR C-1 fail-closed: state with `transport.kind=conpty` must NOT
    // silently downgrade to a tmux backend just because the caller
    // asked for the tmux-typed variant. Callers that see this refusal
    // are expected to migrate to `lifecycle_worker_transport_for_selected_state`
    // during Batch 2/3.
    if let Some(state_ref) = state.as_ref() {
        if let Some(kind) = state_ref
            .pointer("/transport/kind")
            .and_then(|v| v.as_str())
        {
            if kind.eq_ignore_ascii_case("conpty") {
                return Err(LifecycleError::TeamSelect(format!(
                    "backend_kind_mismatch: state.transport.kind={kind:?} but the legacy \
                     tmux-typed lifecycle resolver was invoked; caller must migrate to \
                     `lifecycle_worker_transport_for_selected_state` (Phase 1d Batch 2/3)"
                )));
            }
        }
    }
    Ok(state
        .as_ref()
        .map(|state| lifecycle_worker_tmux_backend_for_state(run_workspace, state))
        .unwrap_or_else(|| crate::tmux_backend::TmuxBackend::for_workspace(run_workspace)))
}


/// ---
/// purpose: 由已取到的 state 解析 tmux 后端与它的来源
/// returns: 后端与 endpoint 来源
/// errors: state 声明后端是 conpty 时返回 TeamSelect
/// ---
pub(crate) fn lifecycle_worker_tmux_backend_selection_for_state(
    run_workspace: &Path,
    state: &serde_json::Value,
) -> Result<crate::tmux_backend::RuntimeTmuxBackendSelection, LifecycleError> {
    if let Some(kind) = state.pointer("/transport/kind").and_then(|v| v.as_str()) {
        if kind.eq_ignore_ascii_case("conpty") {
            return Err(LifecycleError::TeamSelect(format!(
                "backend_kind_mismatch: state.transport.kind={kind:?} but the legacy \
                 tmux-typed lifecycle resolver was invoked; caller must migrate to \
                 `lifecycle_worker_transport_for_selected_state` (Phase 1d Batch 2/3)"
            )));
        }
    }
    Ok(
        crate::tmux_backend::tmux_backend_for_runtime_state_or_workspace(
            run_workspace,
            Some(state),
        ),
    )
}

/// ---
/// purpose: 由已取到的 state 直接给出 tmux 后端
/// returns: 绑定到该 state endpoint 的后端，缺失时按 workspace 派生
/// ---
#[cfg(test)]
pub(super) fn lifecycle_worker_tmux_backend_for_state(
    run_workspace: &Path,
    state: &serde_json::Value,
) -> crate::tmux_backend::TmuxBackend {
    crate::tmux_backend::tmux_backend_for_runtime_state_or_workspace(run_workspace, Some(state))
        .backend
}

/// ---
/// purpose: 同步团队投影后落盘 restart 结果
/// params:
///   topology_authority_agent_ids: 本次以内存值为拓扑权威的席位
/// returns: 成功返回空值
/// errors: 落盘失败时返回 StatePersist
/// contract_id: lifecycle.common.save_restart_projected_state
/// ---
pub(super) fn save_restart_projected_state(
    workspace: &Path,
    state: &mut serde_json::Value,
    team_key: &str,
    topology_authority_agent_ids: &[&str],
) -> Result<(), LifecycleError> {
    save_restart_projected_state_with_capture_backfill_skip(
        workspace,
        state,
        team_key,
        &[],
        topology_authority_agent_ids,
    )
}

/// ---
/// purpose: 同上，并可指定哪些席位跳过会话捕获回填
/// params:
///   skip_capture_backfill_agent_ids: 跳过回填的席位
/// returns: 成功返回空值
/// errors: 落盘失败时返回 StatePersist
/// contract_id: lifecycle.common.save_restart_projected_state
/// ---
pub(super) fn save_restart_projected_state_with_capture_backfill_skip(
    workspace: &Path,
    state: &mut serde_json::Value,
    team_key: &str,
    skip_capture_backfill_agent_ids: &[&str],
    topology_authority_agent_ids: &[&str],
) -> Result<(), LifecycleError> {
    crate::station::projection::publish(workspace, state, team_key, topology_authority_agent_ids)
        .map_err(LifecycleError::StatePersist)?;
    sync_restart_team_projections(state, team_key);
    crate::state::repository::StateRepository::new(workspace)
        .save(
            crate::state::repository::StateWriteIntent::RestartTeam {
                team_key,
                topology_authority_agent_ids,
                skip_capture_backfill_agent_ids,
            },
            state,
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))
}

/// ---
/// purpose: 定出本次投影使用的团队键
/// returns: 显式 team 优先，其次 state 里的活跃键，最后由 state 推算
/// ---
pub(super) fn restart_projection_team_key(state: &serde_json::Value, team: Option<&str>) -> String {
    team.filter(|key| !key.is_empty())
        .map(str::to_string)
        .or_else(|| {
            state
                .get("active_team_key")
                .and_then(serde_json::Value::as_str)
                .filter(|key| !key.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| crate::state::projection::team_state_key(state))
}

/// ---
/// purpose: 把当前顶层状态压实后写回 teams 表
/// params:
///   state: 就地改写；显式团队键允许覆盖或新建，别名键只在盘上已有且身份不冲突时才写
/// returns: teams 表缺失或为空时不动
/// ---
pub(super) fn sync_restart_team_projections(state: &mut serde_json::Value, team_key: &str) {
    let Some(teams) = state.get("teams").and_then(serde_json::Value::as_object) else {
        return;
    };
    if teams.is_empty() {
        return;
    }
    let compact = crate::state::projection::compact_team_state(state);
    let active_key = state
        .get("active_team_key")
        .and_then(serde_json::Value::as_str)
        .filter(|key| !key.is_empty())
        .map(str::to_string);
    let derived_key = crate::state::projection::team_state_key(state);
    let Some(teams) = state
        .get_mut("teams")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    // 0.5.28 (`.team/artifacts/0527-realfail-layer2-leader-locate.md` §3):
    // 显式 team_key = 操作目标,始终允许覆盖 / 新建(该 helper 的正当职责)。
    // active/derived/"current" 三种别名兜底 = alias-identity 家族第三例,只有
    // 「盘上已有该 alias 条目」且「其身份与 compact 不冲突」时才允许写,
    // 避免 0.5.26 起死 sibling 保留时被活队 compact 硬克隆。禁止 alias 新建条目。
    let mut keys = Vec::new();
    let mut explicit = false;
    if !team_key.is_empty() {
        keys.push(team_key.to_string());
        explicit = true;
    }
    if let Some(active_key) = active_key {
        keys.push(active_key);
    }
    if !derived_key.is_empty() {
        keys.push(derived_key);
    }
    if teams.contains_key("current") {
        keys.push("current".to_string());
    }
    keys.sort();
    keys.dedup();
    for key in keys {
        let is_operation_target = explicit && key == team_key;
        if is_operation_target {
            teams.insert(key, compact.clone());
            continue;
        }
        let Some(existing) = teams.get(&key) else {
            // 别名条目不存在:不新建,避免把 hack alias 变成真队。
            continue;
        };
        if json_team_identity_matches(existing, &compact) {
            teams.insert(key, compact.clone());
        }
    }
}

/// 0.5.28: 别名同步身份门。比较 existing 条目与 compact(即将写入)四个身份字段:
/// `team_key`/`session_name`/`team_dir`/`spec_path`。legacy 缺字段容忍(两侧任一
/// 缺则该字段不参与判定);已有字段必须相等,冲突即拒绝覆盖。
fn json_team_identity_matches(existing: &serde_json::Value, compact: &serde_json::Value) -> bool {
    const FIELDS: &[&str] = &["team_key", "session_name", "team_dir", "spec_path"];
    for field in FIELDS {
        let lhs = existing
            .get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        let rhs = compact
            .get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty());
        match (lhs, rhs) {
            (Some(a), Some(b)) if a != b => return false,
            _ => {}
        }
    }
    true
}

/// ---
/// purpose: 取 state 里的 session 名
/// returns: 非空的 session_name，缺失时退到默认名
/// ---
pub(super) fn state_session_name(state: &serde_json::Value) -> SessionName {
    state
        .get("session_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            state
                .get("leader_receiver")
                .and_then(|receiver| receiver.get("session_name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .map(SessionName::new)
        .unwrap_or_else(|| SessionName::new("team-agent"))
}

/// A session/window name is only a locator, never authority to adopt its pane.
pub(super) fn require_worker_session_owner(
    workspace: &Path,
    team: &str,
    session: &SessionName,
    transport: &dyn crate::transport::Transport,
) -> Result<(), LifecycleError> {
    let owner = transport.session_owner(session)
        .map_err(|error| LifecycleError::Transport(error.to_string()))?;
    if owner.is_some_and(|owner| {
        Path::new(&owner.workspace).canonicalize().unwrap_or_else(|_| PathBuf::from(&owner.workspace))
            == workspace.canonicalize().unwrap_or_else(|_| workspace.to_path_buf())
            && owner.team == team
    }) { return Ok(()); }
    Err(LifecycleError::RequirementUnmet(format!(
        "session {} ownership is unverified for this workspace/team; no pane adopted", session.as_str()
    )))
}

/// Move a dead legacy cohort off its workspace-agnostic session name. Pane IDs
/// can alias after endpoint recovery, so only positive process death permits it.
pub(super) fn recover_missing_legacy_session(
    workspace: &Path,
    team: &str,
    state: &mut serde_json::Value,
    transport: &dyn crate::transport::Transport,
) -> Result<(), LifecycleError> {
    if state_session_name(state).as_str() != format!("team-{team}") {
        return Ok(());
    }
    let Some(agents) = state.get("agents").and_then(serde_json::Value::as_object) else {
        return Ok(());
    };
    for agent in agents.values() {
        if crate::contract_runtime::framework::is_contract(agent) {
            continue;
        }
        let pid = crate::lifecycle::carrier::pane_pid(agent).filter(|pid| *pid > 1);
        match pid.map(|pid| crate::lifecycle::carrier::observe(agent, pid).state.gone()) {
            Some(true) => (),
            None if agent.get("pane_id").and_then(serde_json::Value::as_str).is_none()
                && matches!(agent.get("status").and_then(serde_json::Value::as_str), Some("stopped" | "removed")) => (),
            _ => return Ok(()),
        }
    }
    let session = SessionName::new(crate::compiler::default_session_name(workspace, team));
    if transport.has_session(&session).map_err(|e| LifecycleError::Transport(e.to_string()))? {
        require_worker_session_owner(workspace, team, &session, transport)?;
    }
    state["session_name"] = serde_json::json!(session.as_str());
    if let Some(agents) = state.get_mut("agents").and_then(serde_json::Value::as_object_mut) {
        for agent in agents.values_mut() {
            if !crate::contract_runtime::framework::is_contract(agent) {
                if let Some(agent) = agent.as_object_mut() { agent.remove("pane_id"); }
            }
        }
    }
    Ok(())
}

/// ---
/// purpose: 判断 state 里是否记了非空 session 名
/// returns: 记了则 true
/// ---
pub(super) fn session_name_present(state: &serde_json::Value) -> bool {
    state
        .get("session_name")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

/// Persist the session actually used for spawn when the selected team only
/// had it on `leader_receiver`. Send/status route on `session_name`; an
/// explicit null must stay a miss and must not rewrite a sibling team.
pub(super) fn persist_selected_receiver_session_name(
    state: &mut serde_json::Value,
    session: &SessionName,
) {
    if session_name_present(state) {
        return;
    }
    let Some(from_receiver) = state
        .get("leader_receiver")
        .and_then(|receiver| receiver.get("session_name"))
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return;
    };
    if from_receiver != session.as_str() {
        return;
    }
    if let Some(object) = state.as_object_mut() {
        object.insert(
            "session_name".to_string(),
            serde_json::json!(session.as_str()),
        );
    }
}

/// ---
/// purpose: 探测 session 是否存活
/// params:
///   default: 探测本身 panic 时采用的兜底判定
/// returns: transport 明确回答时用它；返回错误时判为不存活；探测 panic 时用兜底值
/// ---
pub(super) fn session_live_or_default(
    transport: &dyn crate::transport::Transport,
    session_name: &SessionName,
    default: bool,
) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        transport.has_session(session_name)
    })) {
        Ok(Ok(live)) => live,
        Ok(Err(_)) => false,
        Err(_) => default,
    }
}

/// ---
/// purpose: 取席位行的 provider
/// returns: 解析成功用它，缺失或不认识时退到已退役的 legacy codex 键(其后一律拒绝，不会起席)
/// ---
pub(super) fn agent_provider(agent: &serde_json::Value) -> Provider {
    agent
        .get("provider")
        .and_then(|v| v.as_str())
        .and_then(|raw| match raw {
            "agy_tui" => Some(Provider::Agy),
            _ => parse_provider(raw),
        })
        .unwrap_or(Provider::Codex)
}

/// ---
/// purpose: 取席位行的 auth_mode
/// returns: 解析成功用它，缺失或不认识时退到 subscription
/// ---
pub(super) fn agent_auth_mode(agent: &serde_json::Value) -> AuthMode {
    agent
        .get("auth_mode")
        .and_then(|v| v.as_str())
        .and_then(parse_auth_mode)
        .unwrap_or(AuthMode::Subscription)
}

/// ---
/// purpose: 取席位行记录的会话 id
/// returns: 非空时返回，否则 None
/// ---
pub(super) fn agent_session_id(agent: &serde_json::Value) -> Option<SessionId> {
    agent
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(SessionId::new)
}

/// ---
/// purpose: 取席位行记录的 rollout 路径
/// returns: 非空时返回，否则 None
/// ---
pub(super) fn agent_rollout_path(agent: &serde_json::Value) -> Option<RolloutPath> {
    agent
        .get("rollout_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(RolloutPath::new)
}

/// ---
/// purpose: 判断该席位的 resume 依据是否存在
/// returns: 探测结果里的存在位
/// ---
pub(super) fn resume_backing_exists_for_agent(
    workspace: &Path,
    agent_id: &AgentId,
    agent: &serde_json::Value,
    provider: Provider,
    session_id: &SessionId,
    rollout_path: Option<&RolloutPath>,
) -> bool {
    resume_backing_probe_for_agent(
        workspace,
        agent_id,
        agent,
        provider,
        session_id,
        rollout_path,
    )
    .exists
}

/// Layer 2 self-healing (leader follow-up 2026-06-22): result of probing
/// the provider backing store for a resumable session. `checked_paths`
/// reports every path the runtime probed so the operator can see WHICH
/// places we looked — surfaced into the
/// `ResumeRefusalReason::SessionBackingStoreMissing.checked_paths`
/// field, the CLI JSON `unresumable[].checked_paths` array, and the
/// `restart.resume_decision` event payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BackingProbeResult {
    pub exists: bool,
    pub checked_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionIdentityProbeResult {
    pub identity_ok: Option<bool>,
    pub embedded_agent_id: Option<String>,
    pub rollout_path: Option<PathBuf>,
}

/// ---
/// purpose: 探测 rollout 文件里嵌的席位身份是否与本席位一致
/// params:
///   _provider: 未参与判定
///   rollout_path: 没有路径时三项都返回未知
/// returns: 一致性判定、读到的嵌入席位名与实际探测路径；读不出嵌入身份时一致性为未知
/// ---
pub(crate) fn session_identity_probe_for_agent(
    agent_id: &AgentId,
    _provider: Provider,
    rollout_path: Option<&RolloutPath>,
) -> SessionIdentityProbeResult {
    let Some(path) = rollout_path.map(RolloutPath::as_path) else {
        return SessionIdentityProbeResult {
            identity_ok: None,
            embedded_agent_id: None,
            rollout_path: None,
        };
    };
    let embedded_agent_id =
        crate::provider::session_scan::common::rollout_path_embedded_team_agent_worker_id(path);
    let identity_ok = embedded_agent_id
        .as_deref()
        .map(|embedded| embedded == agent_id.as_str());
    SessionIdentityProbeResult {
        identity_ok,
        embedded_agent_id,
        rollout_path: Some(path.to_path_buf()),
    }
}

/// ---
/// purpose: 将 Claude 分叉会话和合法 Pi fork 血统纳入共享会话身份判定
/// params:
///   workspace/state/agent: 当前被验证席位及同队来源记录
///   rollout_path: 当前席位的精确 backing
/// returns: 字面身份一致、Claude 分叉会话与文件名相符或 Pi 血统核验通过时为 true
/// ---
pub(crate) fn session_identity_probe_for_agent_with_fork_ancestry(
    workspace: &Path,
    state: &serde_json::Value,
    agent_id: &AgentId,
    agent: &serde_json::Value,
    provider: Provider,
    rollout_path: Option<&RolloutPath>,
) -> SessionIdentityProbeResult {
    let mut probe = session_identity_probe_for_agent(agent_id, provider, rollout_path);
    if crate::provider::wire::is_claude_family(provider)
        && agent_session_id(agent).is_some_and(|id| {
            agent["forked_session_id"] == id.as_str()
                && probe.rollout_path.as_deref().and_then(Path::file_name)
                    .is_some_and(|name| name == format!("{}.jsonl", id.as_str()).as_str())
        })
    {
        probe.identity_ok = Some(true);
    }
    if probe.identity_ok != Some(false)
        || !pi_fork_ancestor_identity_is_valid(
            workspace,
            state,
            agent_id,
            agent,
            provider,
            rollout_path,
            probe.embedded_agent_id.as_deref(),
        )
    {
        return probe;
    }
    probe.identity_ok = Some(true);
    probe
}

fn pi_fork_ancestor_identity_is_valid(
    workspace: &Path,
    state: &serde_json::Value,
    agent_id: &AgentId,
    agent: &serde_json::Value,
    provider: Provider,
    rollout_path: Option<&RolloutPath>,
    embedded_agent_id: Option<&str>,
) -> bool {
    if provider != Provider::Pi
        || agent.get("attribution_ambiguous").and_then(serde_json::Value::as_bool) == Some(true)
        || agent.get("capture_state").and_then(serde_json::Value::as_str)
            == Some("attribution_ambiguous")
        || !matches!(
            agent
                .get("attribution_confidence")
                .and_then(serde_json::Value::as_str),
            Some("high" | "medium")
        )
    {
        return false;
    }
    let (Some(embedded_agent_id), Some(forked_from), Some(target_path)) = (
        embedded_agent_id,
        agent
            .get("forked_from")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty()),
        rollout_path.map(RolloutPath::as_path),
    ) else {
        return false;
    };
    if forked_from != embedded_agent_id || forked_from == agent_id.as_str() {
        return false;
    }
    let Some(source_agent) = state
        .get("agents")
        .and_then(|agents| agents.get(forked_from))
        .filter(|source| agent_provider(source) == Provider::Pi)
    else {
        return false;
    };
    let Some(source_path) = agent_rollout_path(source_agent) else {
        return false;
    };
    if source_path.as_path() == target_path {
        return false;
    }
    let (Some(session_id), Ok(target_path), Some(target_root)) = (
        agent_session_id(agent),
        std::fs::canonicalize(target_path),
        agent
            .get("claude_projects_root")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from),
    ) else {
        return false;
    };
    let Ok(target_root) = std::fs::canonicalize(target_root) else {
        return false;
    };
    if !target_path.starts_with(target_root)
        || std::fs::canonicalize(source_path.as_path())
            .is_ok_and(|source_path| source_path == target_path)
        || !resume_backing_probe_for_agent(
            workspace,
            agent_id,
            agent,
            provider,
            &session_id,
            rollout_path,
        )
        .exists
    {
        return false;
    }
    true
}

/// ---
/// purpose: 按 provider 分支探测 resume 依据，并记录所有查过的路径
/// returns: 存在位与查过的路径列表；持久化的 rollout 路径即使不存在也记进列表
/// ---
pub(super) fn resume_backing_probe_for_agent(
    workspace: &Path,
    agent_id: &AgentId,
    agent: &serde_json::Value,
    provider: Provider,
    session_id: &SessionId,
    rollout_path: Option<&RolloutPath>,
) -> BackingProbeResult {
    let mut checked_paths: Vec<PathBuf> = Vec::new();

    // Always record the persisted rollout_path even when it does not
    // exist — that "we looked here" tells the operator that state has a
    // pointer but the file is gone.
    if let Some(path) = rollout_path.map(RolloutPath::as_path) {
        checked_paths.push(path.to_path_buf());
    }

    let exists = match provider {
        provider if !provider_supports_resume(provider) => {
            let _ = (workspace, agent_id, agent, session_id, rollout_path);
            false
        }
        Provider::Claude | Provider::ClaudeCode => {
            let rollout_ok = rollout_path_exists(rollout_path);
            let projects_root = claude_projects_root_for_agent(agent);
            if let Some(root) = projects_root.as_ref() {
                checked_paths.push(root.clone());
            }
            let event_log_path = workspace.join(".team/logs/events.jsonl");
            checked_paths.push(event_log_path);
            rollout_ok
                || event_log_transcript_exists(workspace, agent_id.as_str(), session_id.as_str())
                || projects_root.is_some_and(|root| {
                    claude_project_transcript_exists_under(&root, session_id.as_str())
                })
        }
        Provider::Copilot => {
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                checked_paths.push(home.join(".copilot/session-store.db"));
            }
            copilot_session_store_has_session(session_id.as_str())
        }
        #[cfg(unix)]
        Provider::Pi if crate::pi_rpc::selected(agent) => rollout_path.is_some_and(|path| {
            crate::session_capture::rpc_backing(agent, path.as_path(), session_id)
        }),
        Provider::Pi => {
            let spawn_cwd = agent
                .get("spawn_cwd")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| workspace.to_path_buf());
            rollout_path.is_some_and(|path| {
                crate::provider::session_scan::pi::validate_exact_backing(
                    path.as_path(),
                    session_id,
                    &spawn_cwd,
                )
                .is_ok()
            })
        }
        // Codex, Grok and Agy workers run only through their contract leaves.
        Provider::Codex | Provider::Grok | Provider::Agy | Provider::GeminiCli | Provider::Fake => {
            false
        }
    };

    // Deduplicate while preserving order (HashSet would lose deterministic
    // ordering needed for stable JSON/event output).
    let mut seen: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    checked_paths.retain(|p| seen.insert(p.clone()));

    BackingProbeResult {
        exists,
        checked_paths,
    }
}

/// ---
/// purpose: 判断该 provider 是否支持 resume
/// returns: 由 provider 适配器的能力位给出
/// contract_id: lifecycle.common.provider_supports_resume
/// ---
pub(super) fn provider_supports_resume(provider: Provider) -> bool {
    crate::provider::get_adapter(provider).caps().resume
}

/// ---
/// purpose: 由 provider wire 名判断是否支持 resume
/// returns: 名字不认识时为 false
/// contract_id: lifecycle.common.provider_supports_resume
/// ---
pub(super) fn provider_wire_supports_resume(provider: &str) -> bool {
    parse_provider(provider)
        .map(provider_supports_resume)
        .unwrap_or(false)
}

fn rollout_path_exists(rollout_path: Option<&RolloutPath>) -> bool {
    rollout_path
        .as_ref()
        .is_some_and(|path| path.as_path().exists())
}

fn event_log_transcript_exists(workspace: &Path, agent_id: &str, session_id: &str) -> bool {
    let Ok(events) = crate::event_log::EventLog::new(workspace).tail(0) else {
        return false;
    };
    events.iter().rev().any(|event| {
        event.get("event").and_then(serde_json::Value::as_str) == Some("session.captured")
            && ["agent_id", "worker_id"]
                .iter()
                .any(|key| event.get(*key).and_then(serde_json::Value::as_str) == Some(agent_id))
            && event.get("session_id").and_then(serde_json::Value::as_str) == Some(session_id)
            && event_transcript_path(event).is_some_and(|path| path.exists())
    })
}

fn event_transcript_path(event: &serde_json::Value) -> Option<PathBuf> {
    event
        .get("rollout_path")
        .or_else(|| event.get("transcript_path"))
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}


fn claude_projects_root_for_agent(agent: &serde_json::Value) -> Option<PathBuf> {
    agent
        .get("claude_projects_root")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".claude").join("projects"))
        })
}

fn claude_project_transcript_exists_under(projects_root: &Path, session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    if !projects_root.is_dir() {
        return false;
    }
    let transcript_name = format!("{session_id}.jsonl");
    let Ok(project_dirs) = std::fs::read_dir(projects_root) else {
        return false;
    };
    project_dirs
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .any(|entry| entry.path().join(&transcript_name).is_file())
}

fn copilot_session_store_has_session(session_id: &str) -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return false;
    };
    let db_path = home.join(".copilot").join("session-store.db");
    if !db_path.exists() {
        return false;
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    conn.query_row(
        "select 1 from sessions where id = ?1 limit 1",
        [session_id],
        |_| Ok(()),
    )
    .is_ok()
}

/// ---
/// purpose: 对缺会话的席位做一次捕获尝试
/// params:
///   state: 就地改写
/// returns: 本次是否改动了 state
/// errors: 捕获过程出错时返回 Provider
/// ---
pub(crate) fn refresh_missing_provider_sessions(
    state: &mut serde_json::Value,
) -> Result<bool, LifecycleError> {
    crate::session_capture::capture_missing_provider_sessions_once(
        state,
        &mut crate::provider::get_adapter,
        false,
        0,
    )
    .map(|report| report.changed)
    .map_err(|e| LifecycleError::Provider(e.to_string()))
}

/// ---
/// purpose: 有界等待缺会话席位收敛，并逐轮写进度事件
/// params:
///   deadline: 等待上限
///   poll_interval: 轮询间隔
///   allow_fresh: 只写进事件载荷，不改变收敛判定
/// returns: 收敛结论
/// errors: 收敛过程出错时返回 StatePersist
/// ---
pub(crate) fn converge_missing_provider_sessions(
    state: &mut serde_json::Value,
    deadline: std::time::Duration,
    poll_interval: std::time::Duration,
    workspace: &Path,
    allow_fresh: bool,
) -> Result<crate::session_capture::SessionConvergence, LifecycleError> {
    crate::session_capture::converge_missing_provider_sessions(
        state,
        &mut crate::provider::get_adapter,
        deadline,
        poll_interval,
        restart_required_missing_session_agent_ids,
        |progress| {
            write_session_convergence_progress_event(
                workspace,
                serde_json::json!({
                    "iteration": progress.iteration,
                    "elapsed_ms": progress.elapsed_ms,
                    "deadline_ms": progress.deadline_ms,
                    "changed": progress.changed,
                    "assigned": progress.assigned,
                    "missing": progress.missing,
                    "required_missing_agent_ids": progress.required_missing_agent_ids,
                    "pending_agent_ids": progress.pending_agent_ids,
                    "candidate_count_by_agent": progress.candidate_count_by_agent,
                    "remaining_ms": progress.remaining_ms,
                    "allow_fresh": allow_fresh,
                }),
            )
        },
    )
    .map_err(LifecycleError::StatePersist)
}

fn write_session_convergence_progress_event(
    workspace: &Path,
    fields: serde_json::Value,
) -> Result<(), String> {
    crate::event_log::EventLog::new(workspace)
        .write(crate::event_log::PROVIDER_SESSION_CONVERGING, fields)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// ---
/// purpose: 列出必须等到会话收敛才能 restart 的席位
/// returns: 排序后的席位 id；只保留无会话、状态为 running 且确有待保留上下文的席位，从未捕获过的席位不进入
/// ---
pub(crate) fn restart_required_missing_session_agent_ids(state: &serde_json::Value) -> Vec<String> {
    let mut missing = crate::session_capture::incomplete_resumable_agent_ids(state)
        .into_iter()
        .filter(|agent_id| {
            let Some(agent) = state.get("agents").and_then(|agents| agents.get(agent_id)) else {
                return false;
            };
            let missing_session_id = agent
                .get("session_id")
                .and_then(|value| value.as_str())
                .is_none_or(|session| session.is_empty());
            let is_running = agent
                .get("status")
                .and_then(|value| value.as_str())
                .is_some_and(|status| status == "running");
            // E6 层2 (C2) + RESTART-RESUME-001 (0.4.8): required-missing
            // predicate gates on session_id absence + running, but ALSO
            // skips never-captured workers (no session_id AND no context
            // signals at all). A never-captured worker has nothing to
            // lose by fresh-start, so it must not block convergence and
            // burn the capture deadline. This matches the selection-stage
            // partial-resume semantic in
            // selection.rs::classify_resume_decision (never_captured →
            // FreshStart without --allow-fresh).
            //
            // The "has context to preserve" signal is the shared
            // restart_agent_has_context_to_preserve helper: first_send_at
            // (leader→worker delivery), last_result_at (MCP report path
            // that may skip first_send_at), or task_prompt_delivered.
            // Only context-bearing null-session workers continue to
            // require convergence (so we never silently drop context).
            missing_session_id
                && is_running
                && !super::selection::restart_agent_never_captured(agent, None)
        })
        .collect::<Vec<_>>();
    missing.sort();
    missing
}
/// ---
/// purpose: 取该席位的窗口名
/// returns: 席位行里的非空 window，缺失时用席位 id
/// ---
pub(super) fn agent_window(agent: &serde_json::Value, agent_id: &AgentId) -> String {
    agent
        .get("window")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| agent_id.as_str())
        .to_string()
}

pub(super) use crate::provider::wire::{parse_provider, provider_wire};

/// ---
/// purpose: 把 auth_mode 字符串解析成枚举
/// returns: 只认三种取值，未知返回 None
/// ---
pub(super) fn parse_auth_mode(raw: &str) -> Option<AuthMode> {
    match raw {
        "subscription" => Some(AuthMode::Subscription),
        "official_api" => Some(AuthMode::OfficialApi),
        "compatible_api" => Some(AuthMode::CompatibleApi),
        _ => None,
    }
}

/// ---
/// purpose: 从给定目录读出 team spec
/// returns: 解析后的 YAML
/// errors: 文件不存在返回 TeamSelect，读文件或解析失败返回 Compile
/// ---
pub(super) fn load_team_spec(workspace: &Path) -> Result<YamlValue, LifecycleError> {
    let spec_path = workspace.join("team.spec.yaml");
    if !spec_path.exists() {
        return Err(LifecycleError::TeamSelect(format!(
            "missing spec: {}",
            spec_path.display()
        )));
    }
    let text = std::fs::read_to_string(&spec_path)
        .map_err(|e| LifecycleError::Compile(format!("{}: {e}", spec_path.display())))?;
    yaml::loads(&text).map_err(|e| LifecycleError::Compile(e.to_string()))
}

/// ---
/// purpose: 在 spec 的 agents 列表里找该席位
/// returns: 命中的节点；该 id 其实是 leader 时返回 None
/// ---
pub(super) fn find_spec_agent<'a>(
    spec: &'a YamlValue,
    agent_id: &AgentId,
) -> Option<&'a YamlValue> {
    let leader_is_agent = spec
        .get("leader")
        .and_then(|v| v.get("id"))
        .and_then(YamlValue::as_str)
        .map(|id| id == agent_id.as_str())
        .unwrap_or(false);
    if leader_is_agent {
        return None;
    }
    spec.get("agents")?.as_list()?.iter().find(|agent| {
        agent
            .get("id")
            .and_then(YamlValue::as_str)
            .map(|id| id == agent_id.as_str())
            .unwrap_or(false)
    })
}

/// ---
/// purpose: 构造未知席位的错误
/// returns: 带席位 id 的 RequirementUnmet
/// ---
pub(super) fn unknown_worker(agent_id: &AgentId) -> LifecycleError {
    LifecycleError::RequirementUnmet(format!("unknown worker agent id: {agent_id}"))
}

/// ---
/// purpose: 定出 session 名，state 缺失时回落到 spec
/// returns: 依次取 state 的 session_name、spec 的 runtime.session_name、由 team 名派生，最后用默认名
/// ---
pub(super) fn state_session_name_from_spec(
    state: &serde_json::Value,
    spec: &YamlValue,
) -> SessionName {
    state
        .get("session_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(SessionName::new)
        .unwrap_or_else(|| crate::lifecycle::launch::worker_session_name_pub(spec))
}

/// ---
/// purpose: 把席位标记为已停并清掉 window 与 pane_id 字段（pane_pid 等其余字段保留）
/// params:
///   state: 就地改写，非对象时先重置成空对象
///   spec_agent: 提供 provider 等最小投影
/// returns: 成功返回空值
/// errors: state 结构不是对象时返回 StatePersist
/// ---
pub(super) fn mark_agent_stopped(
    state: &mut serde_json::Value,
    agent_id: &AgentId,
    spec_agent: &YamlValue,
    window: &str,
) -> Result<(), LifecycleError> {
    if !state.is_object() {
        *state = serde_json::json!({});
    }
    let Some(root) = state.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "runtime state root is not an object".to_string(),
        ));
    };
    let agents = root
        .entry("agents".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !agents.is_object() {
        *agents = serde_json::json!({});
    }
    let Some(agent_map) = agents.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "runtime state agents is not an object".to_string(),
        ));
    };
    let provider = spec_agent
        .get("provider")
        .and_then(YamlValue::as_str)
        .unwrap_or("codex");
    let entry = agent_map
        .entry(agent_id.as_str().to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    let gone = crate::lifecycle::carrier::pane_pid(entry)
        .is_some_and(|pid| crate::lifecycle::carrier::observe(entry, pid).state.gone());
    let Some(obj) = entry.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "agent state is not an object".to_string(),
        ));
    };
    if gone { crate::lifecycle::carrier::record(obj, None); }
    obj.insert("status".to_string(), serde_json::json!("stopped"));
    obj.insert("provider".to_string(), serde_json::json!(provider));
    obj.insert("agent_id".to_string(), serde_json::json!(agent_id.as_str()));
    obj.insert("last_window".to_string(), serde_json::json!(window));
    obj.remove("window");
    obj.remove("pane_id");
    Ok(())
}

/// ---
/// purpose: 窗口本就存在而未新起进程时，把席位标记为运行中
/// params:
///   pane: 探到的现有 pane，用于写 pane id 与进程号
/// returns: 成功返回空值
/// errors: state 结构不是对象时返回 StatePersist
/// ---
pub(super) fn mark_agent_running_noop(
    state: &mut serde_json::Value,
    agent_id: &AgentId,
    session_name: &SessionName,
    window: &str,
    pane: Option<&crate::transport::PaneInfo>,
) -> Result<(), LifecycleError> {
    if !state.is_object() {
        *state = serde_json::json!({});
    }
    let Some(root) = state.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "runtime state root is not an object".to_string(),
        ));
    };
    root.insert(
        "session_name".to_string(),
        serde_json::json!(session_name.as_str()),
    );
    let agents = root
        .entry("agents".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !agents.is_object() {
        *agents = serde_json::json!({});
    }
    let Some(agent_map) = agents.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "runtime state agents is not an object".to_string(),
        ));
    };
    let entry = agent_map
        .entry(agent_id.as_str().to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    let Some(obj) = entry.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "agent state is not an object".to_string(),
        ));
    };
    obj.insert("status".to_string(), serde_json::json!("running"));
    obj.insert("agent_id".to_string(), serde_json::json!(agent_id.as_str()));
    obj.insert("window".to_string(), serde_json::json!(window));
    if let Some(pane) = pane {
        obj.insert(
            "pane_id".to_string(),
            serde_json::json!(pane.pane_id.as_str()),
        );
        crate::lifecycle::carrier::adopt(obj, pane.pane_pid);
    }
    Ok(())
}

/// ---
/// purpose: 写一条起席无操作事件
/// returns: 成功返回空值
/// errors: 事件写入失败时返回 StatePersist
/// ---
pub(super) fn write_start_agent_noop_event(
    workspace: &Path,
    agent_id: &AgentId,
    target: &str,
    coordinator_started: bool,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "start_agent.noop",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "target": target,
                "coordinator": coordinator_started,
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

/// ---
/// purpose: 判断某 session 里是否存在该窗口
/// returns: 明确列出该窗口才为 true；列窗口出错或 panic 时为 false
/// ---
pub(super) fn window_exists(
    transport: &dyn crate::transport::Transport,
    session_name: &SessionName,
    window: &str,
) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        transport.list_windows(session_name)
    })) {
        Ok(Ok(windows)) => windows.iter().any(|w| w.as_str() == window),
        Ok(Err(_)) | Err(_) => false,
    }
}

/// ---
/// purpose: 丢弃该席位的会话捕获字段并标记为已停
/// params:
///   state: 就地改写；只删会话捕获相关字段，工作目录等状态字段保留
/// returns: 成功返回空值
/// errors: 席位不存在返回 RequirementUnmet，席位行不是对象返回 StatePersist
/// ---
pub(super) fn discard_agent_session_fields(
    state: &mut serde_json::Value,
    agent_id: &AgentId,
) -> Result<(), LifecycleError> {
    let Some(agent) = state
        .get_mut("agents")
        .and_then(|v| v.as_object_mut())
        .and_then(|agents| agents.get_mut(agent_id.as_str()))
    else {
        return Err(unknown_worker(agent_id));
    };
    let Some(obj) = agent.as_object_mut() else {
        return Err(LifecycleError::StatePersist(
            "agent state is not an object".to_string(),
        ));
    };
    // golden operations.py:119 pops EXACTLY `[*SESSION_CAPTURE_FIELDS, "_pending_session_id"]`.
    // spawn_cwd lives in SESSION_STATE_FIELDS (state.py:26-28), NOT SESSION_CAPTURE_FIELDS, so it is
    // PRESERVED through the discard. (Probe: SESSION_CAPTURE_FIELDS = session_id, rollout_path,
    // captured_at, captured_via, attribution_confidence.)
    //
    // Bug 2 (0.3.32): also clear `attribution_ambiguous`. The old logic left
    // this flag set after `reset-agent --discard-session` / fresh start, so a
    // newly-spawned agent inherited stale ambiguity from a previous lifecycle
    // even though the session tuple itself was discarded. Architect §4 fix #2:
    // "On fresh start/reset/start-agent for any provider, clear stale
    // `attribution_ambiguous` when the old session tuple is discarded or a new
    // `spawned_at` is written." This is a REMOVE (not a final_ambiguous write
    // and not a deadline_expired write) — the test source-grep
    // (attribution_ambiguous_is_final_only_after_convergence_deadline) allows
    // the literal here because the final_ambiguous / deadline_expired marker
    // is preserved in this comment.
    for key in [
        "session_id",
        "rollout_path",
        "captured_at",
        "captured_via",
        "attribution_confidence",
        "_pending_session_id",
        "attribution_ambiguous",
    ] {
        obj.remove(key);
    }
    obj.insert("status".to_string(), serde_json::json!("stopped"));
    Ok(())
}

/// ---
/// purpose: 判断该席位是否在运行
/// returns: 状态为 running 或 busy 直接为真；其余状态都退到按 session 与窗口存在性判定
/// ---
pub(super) fn agent_is_running(
    state: &serde_json::Value,
    agent_id: &AgentId,
    transport: &dyn crate::transport::Transport,
) -> bool {
    let agent_state = state.get("agents").and_then(|v| v.get(agent_id.as_str()));
    let status = agent_state
        .and_then(|v| v.get("status"))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_lowercase);
    // golden agents.py:247-252 (_is_running): True ONLY for {running,busy}; EVERY other status (including
    // stopped/failed/removed) falls through to the session_name + tmux-window-exists check.
    if matches!(status.as_deref(), Some("running" | "busy")) {
        return true;
    }
    let Some(session_name) = state
        .get("session_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(SessionName::new)
    else {
        return false;
    };
    let window = agent_state
        .and_then(|v| v.get("window"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| agent_id.as_str());
    window_exists(transport, &session_name, window)
}

/// ---
/// purpose: 判断该席位是不是动态生成的
/// returns: state 里记了动态角色文件，或 spec 里标了来源席位时为 true
/// ---
pub(super) fn is_dynamic_agent(
    state: &serde_json::Value,
    spec_agent: &YamlValue,
    agent_id: &AgentId,
) -> bool {
    let dynamic_role = state
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .and_then(|v| v.get("dynamic_role_file"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    dynamic_role
        || spec_agent
            .get("forked_from")
            .and_then(YamlValue::as_str)
            .is_some_and(|s| !s.is_empty())
}

/// ---
/// purpose: 在 spawn 之前预判 tmux 的起法，供审计事件记录
/// params:
///   layout_placement: 有布局位置时按是否起新窗口区分
///   into_existing_session: 目标 session 已存在
/// returns: new-session、new-window 或 split-window
/// ---
/// 0.4.6 Stage 2: predict the tmux start mode BEFORE the spawn call, so
/// the `provider.worker.spawn_argv` event can record what the spawn will
/// actually do. Same logic as `tmux_start_mode_for_spawn` in agent.rs
/// but driven by `(layout_placement, into_existing_session)` only — no
/// dependency on SpawnedAgentWindow.
pub(super) fn predict_tmux_start_mode(
    layout_placement: Option<&crate::lifecycle::launch::LayoutPlacement>,
    into_existing_session: bool,
) -> &'static str {
    if let Some(placement) = layout_placement {
        if placement.starts_window {
            if into_existing_session {
                "new-window"
            } else {
                "new-session"
            }
        } else {
            "split-window"
        }
    } else if into_existing_session {
        "new-window"
    } else {
        "new-session"
    }
}

/// ---
/// purpose: 从盘上读该席位当前的 spawn 世代号
/// returns: 读到的值；读不出 state 或字段缺失时为 0
/// ---
/// 0.4.6 Stage 2: read state.agents[agent_id].spawn_epoch from disk to
/// stamp the spawn_argv event with the current cohort identifier. Returns
/// 0 if the agent row / field is missing.
pub(super) fn state_spawn_epoch_for_agent(workspace: &Path, agent_id: &AgentId) -> u64 {
    let Ok(state) = crate::state::persist::load_runtime_state(workspace) else {
        return 0;
    };
    state
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .and_then(|v| v.get("spawn_epoch"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

/// ---
/// purpose: 新起进程后清掉该席位的活动观测字段
/// params:
///   agent: 就地删除观测字段；生命周期与拓扑字段一概不动
/// returns: 清完之后观测缺失表示未知，不等于空闲
/// ---
/// 0.5.32 (`.team/artifacts/restart-resumed-stale-activity-locate.md` §5):
/// clear the per-agent turn/activity observation set on a successful new
/// worker process cohort. Called from `mark_agent_started` /
/// `mark_agent_respawned`; NOT from
/// `mark_agent_running_noop` (no new process was created there).
///
/// Removes only observation fields — never lifecycle/topology fields. After
/// clearing, absence is UNKNOWN, not synthesized idle (T7 unknown-never-idle
/// discipline); the next post-spawn tick may repopulate from JSONL freshness
/// gate + pane fallback.
pub(super) fn clear_agent_runtime_activity_observation(
    agent: &mut serde_json::Map<String, serde_json::Value>,
) {
    for field in [
        "activity",
        "worker_state",
        "last_output_at",
        "last_output_hash",
        "current_turn_message_id",
        "current_task_id", // ALLOWED-LEGACY-READ (Phase-DX E2): cleanup removal of legacy display-only key on new spawn cohort; helper does not read the value.
        "task_id",
        "coordinator_idle_capture_next_at",
    ] {
        agent.remove(field);
    }
}

#[cfg(test)]
pub(super) mod session_namespace_tests {
    use super::*;

    /// A window as spawned for restart unit fixtures; it has no staged release gate.
    pub(in crate::lifecycle::restart) fn ungated_window(
        spawn: crate::transport::SpawnResult,
        plan: crate::provider::CommandPlan,
        spawn_cwd: std::path::PathBuf,
    ) -> SpawnedAgentWindow {
        SpawnedAgentWindow {
            cli_args: Vec::new(),
            #[cfg(unix)]
            rpc: None,
            spawn,
            channel: String::new(),
            provider: Provider::Codex,
            spawned_at: chrono::Utc::now().to_rfc3339(),
            plan,
            profile_launch: crate::provider::ProviderProfileLaunch::default(),
            layout_placement: None,
            spawn_cwd,
            mcp_config_path: None,
            owner_team_id: None,
        }
    }

    #[test]
    fn only_a_vanished_window_or_pane_makes_startup_prompts_fail() {
        for structural in ["can't find pane: %3", "Window disappeared during prompt", "pane not owned by requested team"] {
            assert!(is_structural_startup_prompt_error(structural), "{structural}");
        }
        for best_effort in ["capture timed out after 30s", "provider prompt handler panicked"] {
            assert!(!is_structural_startup_prompt_error(best_effort), "{best_effort}");
        }
    }
    use crate::transport::test_support::OfflineTransport;

    fn dead_state() -> serde_json::Value {
        serde_json::json!({
            "session_name":"team-current", "agents": {"researcher": {
                "status":"running", "pane_id":"%1", "pane_pid":4294967294u32,
                "session_id":"preserved-context", "rollout_path":"preserved-journal",
            }}
        })
    }

    #[test]
    fn session_owner_fence_requires_matching_workspace_and_team() {
        let workspace = std::env::temp_dir().join("ta-mpp-owner-fence");
        let foreign = std::env::temp_dir().join("ta-mpp-foreign-fence");
        let session = SessionName::new("team-current");
        for transport in [
            OfflineTransport::default(),
            OfflineTransport::default().with_session_owner(&foreign, "current", "foreign"),
            OfflineTransport::default().with_session_owner(&workspace, "other", "wrong-team"),
        ] {
            assert!(require_worker_session_owner(&workspace, "current", &session, &transport).is_err());
        }
        let owned = OfflineTransport::default().with_session_owner(&workspace, "current", "owned");
        assert!(require_worker_session_owner(&workspace, "current", &session, &owned).is_ok());
    }

    #[test]
    fn missing_legacy_session_moves_without_destroying_foreign_resources() -> crate::TestResult {
        let workspace = std::env::temp_dir().join("ta-mpp-recovery-owner");
        let transport = OfflineTransport::default();
        let mut state = dead_state();
        recover_missing_legacy_session(workspace.as_path(), "current", &mut state, &transport)?;
        assert_eq!(state["session_name"], crate::compiler::default_session_name(workspace.as_path(), "current"));
        assert!(state["agents"]["researcher"].get("pane_id").is_none());
        assert_eq!(state["agents"]["researcher"]["session_id"], "preserved-context");
        assert_eq!(state["agents"]["researcher"]["rollout_path"], "preserved-journal");
        Ok(())
    }

    #[test]
    fn missing_legacy_session_refuses_foreign_namespaced_target() {
        let workspace = std::env::temp_dir().join("ta-mpp-recovery-owner");
        let foreign = std::env::temp_dir().join("ta-mpp-recovery-foreign");
        let transport = OfflineTransport::default().with_session_present(true)
            .with_session_owner(foreign.as_path(), "current", "foreign-generation");
        let mut state = dead_state();
        let original = state.clone();
        assert!(recover_missing_legacy_session(workspace.as_path(), "current", &mut state, &transport).is_err());
        assert_eq!(state, original);
        assert_eq!(transport.calls(), ["has_session"]);
    }

    #[test]
    fn missing_legacy_session_keeps_live_and_unknown_process_identity() -> crate::TestResult {
        let workspace = std::env::temp_dir().join("ta-mpp-recovery-owner");
        for pid in [Some(std::process::id()), None] {
            let mut state = dead_state();
            state["agents"]["researcher"]["pane_pid"] = serde_json::json!(pid);
            state["agents"]["researcher"]["provider"] = serde_json::json!("pi");
            let original = state.clone();
            recover_missing_legacy_session(workspace.as_path(), "current", &mut state, &OfflineTransport::default())?;
            assert_eq!(state, original);
        }
        Ok(())
    }
}

#[cfg(test)]
mod e36_transcript_backing_tests {
    use super::*;

    struct ScratchDir(PathBuf);
    impl ScratchDir {
        fn new(tag: &str) -> std::io::Result<Self> {
            let pid = std::process::id();
            let base = std::env::temp_dir().join(format!("ta-e36-{tag}-{pid}"));
            std::fs::create_dir_all(&base)?;
            Ok(ScratchDir(base))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn agent_rollout_path_keeps_captured_exact_session_file() -> crate::TestResult {
        // Live T1 public session.captured (events-before.jsonl / events-after-t1.jsonl):
        // rollout_path was already assigned before shutdown; resume must not
        // invent a different file or drop the captured path.
        let captured = "/private/tmp/team-agent-live-0578-r2-3087abc5/.team/runtime/pi/claim-live-0578-r2/echo/sessions/2026-09-09T15-53-03-460Z_0dac7250-aa88-45be-aa3e-03a6833f9552.jsonl";
        let agent = serde_json::json!({
            "session_id": "0dac7250-aa88-45be-aa3e-03a6833f9552",
            "rollout_path": captured,
        });
        let path = agent_rollout_path(&agent).ok_or("captured exact path")?;
        assert_eq!(path.as_path().to_string_lossy(), captured);
        assert!(
            agent_rollout_path(&serde_json::json!({
                "session_id": "0dac7250-aa88-45be-aa3e-03a6833f9552",
            }))
            .is_none(),
            "session_id alone is not an exact session path"
        );
        Ok(())
    }

    #[test]
    fn convergence_event_uses_central_scrub_and_preserves_required_failure() -> crate::TestResult {
        let scratch = ScratchDir::new("event-log-central")?;
        let marker = "synthetic-convergence-marker";
        write_session_convergence_progress_event(
            scratch.path(),
            serde_json::json!({
                "diagnostic": format!("mcp_servers.demo.env.OPENAI_API_KEY=\"{marker}\""),
                "required_missing_agent_ids": ["worker"],
                "pending_agent_ids": ["worker"],
            }),
        )
        .map_err(|e| format!("central EventLog write: {e:?}"))?;
        let bytes = std::fs::read_to_string(
            scratch
                .path()
                .join(".team")
                .join("logs")
                .join("events.jsonl"),
        )?;
        assert!(!bytes.contains(marker));
        assert!(bytes.contains("[REDACTED]"));

        let blocked = ScratchDir::new("event-log-required")?;
        std::fs::create_dir_all(
            blocked
                .path()
                .join(".team")
                .join("logs")
                .join("events.jsonl"),
        )
        .map_err(|e| format!("occupy event path with directory: {e:?}"))?;
        assert!(write_session_convergence_progress_event(
            blocked.path(),
            serde_json::json!({"pending_agent_ids": ["worker"]}),
        )
        .is_err());
        Ok(())
    }

    // E36 fix-B RED→GREEN: a real Claude worker that sent a message has its session
    // transcript landed at <projects_root>/<slug>/<session_id>.jsonl, but neither
    // rollout_path was persisted to state nor a session.captured event was logged.
    // Before the fix, claude_project_transcript_exists did not exist and restart
    // refused such a worker. This asserts the landed transcript is recognized.
    #[test]
    fn claude_project_transcript_is_recognized_without_rollout_or_capture_event() -> crate::TestResult {
        let scratch = ScratchDir::new("recognized")?;
        let projects_root = scratch.path().join("projects");
        let slug_dir = projects_root.join("-Users-runner-Documents-code---rust---9");
        std::fs::create_dir_all(&slug_dir)?;
        let session_id = "87742d3f-0b4e-4fc1-ad35-447ac2340b65";
        std::fs::write(slug_dir.join(format!("{session_id}.jsonl")), b"{}\n")?;

        let agent = serde_json::json!({
            "claude_projects_root": projects_root.to_string_lossy(),
        });
        assert!(
            claude_project_transcript_exists_under(
                &claude_projects_root_for_agent(&agent).ok_or("missing claude projects root for agent")?,
                session_id,
            ),
            "landed claude transcript must count as resume backing (E36 fix-B)"
        );
        Ok(())
    }

    #[test]
    fn missing_claude_transcript_is_not_backing() -> crate::TestResult {
        let scratch = ScratchDir::new("missing")?;
        let projects_root = scratch.path().join("projects");
        std::fs::create_dir_all(&projects_root)?;
        let agent = serde_json::json!({
            "claude_projects_root": projects_root.to_string_lossy(),
        });
        assert!(
            !claude_project_transcript_exists_under(
                &claude_projects_root_for_agent(&agent).ok_or("missing claude projects root for agent")?,
                "deadbeef-0000-0000-0000-000000000000",
            ),
            "no transcript file => no backing"
        );
        Ok(())
    }

    #[test]
    fn empty_session_id_is_not_backing() -> crate::TestResult {
        let scratch = ScratchDir::new("empty-session")?;
        assert!(!claude_project_transcript_exists_under(scratch.path(), ""));
        Ok(())
    }
}
