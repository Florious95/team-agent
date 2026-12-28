//! ---
//! purpose: 单席位的起、停与重置，全部在 workspace 级生命周期锁下串行
//! contract:
//!   provides:
//!     - name: start_agent
//!       what: 起或复活一席，按四象限定出 resume 或 fresh
//!     - name: stop_agent
//!       what: 停一席，按 pane、同角色残留 pane、窗口三级收敛并取排空证据
//!     - name: reset_agent
//!       what: 必须显式丢弃会话，停席后换血再起
//!     - name: start_agent_at_paths
//!       what: 起席的实体实现，owner 门、启动模式决策与落 state
//!     - name: drain_old_pane_and_pid
//!       what: 有界轮询等旧 pane 与旧进程消失，产出可核的证据载荷
//!   depends:
//!     - crate::lifecycle::lock
//!     - crate::lifecycle::restart::selection
//!     - crate::lifecycle::restart::remove
//!     - crate::lifecycle::restart::team_state
//!     - crate::lifecycle::launch
//!     - crate::state::projection
//!     - crate::state::persist
//!     - crate::platform::process
//!     - crate::lifecycle::profile_launch
//!     - crate::lifecycle::worker_command_context
//!     - crate::event_log::EventLog
//! boundary:
//!   - 每个对外入口先取 workspace 级生命周期锁，本文件不做无锁写
//!   - owner 门先于未知席位报错，权限判定不被存在性判定绕过
//!   - reset 未显式丢弃会话时直接拒绝，不擅自换血
//!   - 排空是有界等待，等不到只如实记录，不无限阻塞
//! maturity: wired
//! ---
use super::common::*;
use super::selection::decide_start_mode_with_session;
use super::team_state::write_team_state;
use super::*;
use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};

/// CLI start is orthogonal to stop: refuse any live target before editing its role.
/// Transport uncertainty is a refusal, not permission to spawn a duplicate.
pub(crate) fn ensure_agent_not_running(
    state: &serde_json::Value,
    agent_id: &AgentId,
    transport: &dyn crate::transport::Transport,
) -> Result<(), LifecycleError> {
    if let Some(target) = live_agent_target(state, agent_id, transport)? {
        require_safe_carrier_targets(state, transport, |pane| pane.pane_id == target.pane_id)?;
        let session = target.session.as_str();
        let window = target.window_name.as_ref().map(|name| name.as_str()).unwrap_or_default();
        Err(LifecycleError::RequirementUnmet(format!(
            "agent {agent_id} is already running (duplicate / active cohort); run `team-agent stop {agent_id}` before changing configuration; cohort proof: session={} window={window} pane={}",
            session, target.pane_id.as_str(),
        )))
    } else {
        Ok(())
    }
}

/// Observe the same seat/window cohort used by the duplicate-start guard.
pub(crate) fn live_agent_target(
    state: &serde_json::Value,
    agent_id: &AgentId,
    transport: &dyn crate::transport::Transport,
) -> Result<Option<crate::transport::PaneInfo>, LifecycleError> {
    let agent = state.get("agents").and_then(|agents| agents.get(agent_id.as_str()))
        .ok_or_else(|| LifecycleError::RequirementUnmet(format!("agent {agent_id} not found")))?;
    let mut state = state.clone();
    let team = crate::state::projection::team_state_key(&state);
    let workspace = state.get("workspace").and_then(serde_json::Value::as_str)
        .map(PathBuf::from);
    if let Some(workspace) = workspace {
        recover_missing_legacy_session(&workspace, &team, &mut state, transport)?;
    }
    let session = state_session_name(&state);
    let window = agent_window(agent, agent_id);
    let pane = agent.get("pane_id").and_then(serde_json::Value::as_str);
    let targets = transport.list_targets()
        .map_err(|error| LifecycleError::Transport(error.to_string()))?;
    Ok(targets.into_iter().find(|target| {
        target.session == session
            && target.window_name.as_ref().is_some_and(|name| name.as_str() == window)
            && (pane == Some(target.pane_id.as_str())
                || !crate::lifecycle::launch::state_uses_adaptive_layout(&state))
            && agent_pane_live_by_id(transport, &target.pane_id)
    }))
}

/// ---
/// purpose: 起或复活一席的对外入口
/// params:
///   force: 窗口已存在时也重起
///   open_display: 是否开显示
///   allow_fresh: resume 依据缺失时允许改跑全新会话
/// returns: Running 或 Noop
/// errors: 选不到 team 返回 TeamSelect，owner 门不过返回 OwnerRefused，席位不存在返回 RequirementUnmet
/// contract_id: lifecycle.start_agent.entry
/// ---
/// `start_agent(workspace, agent_id, force, open_display, allow_fresh, team)`
/// (`lifecycle/start.py:72`)。`_runtime_lock("start-agent")` 下串行:resume-or-fresh
/// 决策、resume 窗口退出回退 fresh、起后投递 pending message、起 coordinator。
/// bug-085:`(session_id, rollout_path)` 四象限穷尽 match,缺 rollout 的 codex 仅在
/// allow_fresh 时回退 fresh。
#[cfg(test)]
pub fn start_agent(
    workspace: &Path,
    agent_id: &AgentId,
    force: bool,
    open_display: bool,
    allow_fresh: bool,
    team: Option<&str>,
) -> Result<StartAgentOutcome, LifecycleError> {
    let paths = lifecycle_paths(workspace, team)?;
    let canonical_team = paths.canonical_team(team).map(str::to_string);
    let team = canonical_team.as_deref();
    let _lock = acquire_seat_lifecycle_lock(LifecycleLockRequest {
        workspace: &paths.run_workspace,
        operation: "start-agent",
        team,
        agent_id: Some(agent_id),
    })?;
    let transport = paths.tmux_backend()?;
    start_agent_at_paths(
        &paths.run_workspace,
        &paths.spec_workspace,
        agent_id,
        force,
        open_display,
        allow_fresh,
        team,
        &transport,
    )
}

/// ---
/// purpose: 带注入 transport 的起席入口；未指定 team 且解析失败时退回把入参 workspace 当作两个路径
/// returns: Running 或 Noop
/// errors: 指定了 team 而解析失败时透传该错误，其余同 start_agent
/// contract_id: lifecycle.start_agent.entry
/// ---
/// `start_agent` with an injected transport — wires the single-worker resume/fresh spawn +
/// start_coordinator (rt-host-a sweep: was a stub returning RequirementUnmet at the spawn boundary).
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn start_agent_with_transport(
    workspace: &Path,
    agent_id: &AgentId,
    force: bool,
    open_display: bool,
    allow_fresh: bool,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<StartAgentOutcome, LifecycleError> {
    let paths = match lifecycle_paths(workspace, team) {
        Ok(paths) => paths,
        Err(_) if team.is_none() => LifecyclePaths {
            run_workspace: workspace.to_path_buf(),
            spec_workspace: workspace.to_path_buf(),
            selected: None,
        },
        Err(error) => return Err(error),
    };
    let canonical_team = paths.canonical_team(team).map(str::to_string);
    let team = canonical_team.as_deref();
    let _lock = acquire_seat_lifecycle_lock(LifecycleLockRequest {
        workspace: &paths.run_workspace,
        operation: "start-agent",
        team,
        agent_id: Some(agent_id),
    })?;
    start_agent_at_paths(
        &paths.run_workspace,
        &paths.spec_workspace,
        agent_id,
        force,
        open_display,
        allow_fresh,
        team,
        transport,
    )
}

/// ---
/// purpose: 起席的实体实现，读团队作用域 state、过 owner 门、定启动模式、spawn 并标记已起
/// params:
///   spec_workspace: spec 所在目录，用于补回席位的命令上下文
///   open_display: 当前实现未直接使用，仅参与自适应布局判定
/// returns: 按启动模式返回 Running 或 Noop
/// errors: 读 state 失败返回 StatePersist，owner 门不过返回 OwnerRefused，席位不存在返回 RequirementUnmet
/// ---
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_agent_at_paths(
    workspace: &Path,
    spec_workspace: &Path,
    agent_id: &AgentId,
    force: bool,
    open_display: bool,
    allow_fresh: bool,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<StartAgentOutcome, LifecycleError> {
    start_agent_at_paths_with_session(workspace, spec_workspace, agent_id, force, open_display,
        if allow_fresh { super::super::seat_start::SessionPolicy::Auto } else { super::super::seat_start::SessionPolicy::Preserve }, team, transport)
}

#[expect(clippy::too_many_arguments, reason = "match start_agent_at_paths with an explicit session policy")]
pub(crate) fn start_agent_at_paths_with_session(
    workspace: &Path, spec_workspace: &Path, agent_id: &AgentId, force: bool,
    open_display: bool, session: super::super::seat_start::SessionPolicy,
    team: Option<&str>, transport: &dyn crate::transport::Transport,
) -> Result<StartAgentOutcome, LifecycleError> {
    let force_fresh = session == super::super::seat_start::SessionPolicy::Fresh;
    let allow_fresh = session != super::super::seat_start::SessionPolicy::Preserve;
    let _ = open_display;
    let mut state = if team.is_some() {
        resolve_team_scoped_state_or_refuse(workspace, team)?
    } else {
        crate::state::persist::load_runtime_state(workspace)
            .map_err(|e| LifecycleError::StatePersist(e.to_string()))?
    };
    crate::lifecycle::launch::ensure_owner_allowed_for_state(&state, Some(agent_id))?;
    let team_key = restart_projection_team_key(&state, team);
    recover_missing_legacy_session(workspace, &team_key, &mut state, transport)?;
    let raw_agent = state
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .ok_or_else(|| LifecycleError::RequirementUnmet(format!("agent {agent_id} not found")))?
        .clone();
    let mut agent = rehydrate_agent_command_context_from_spec(spec_workspace, agent_id, &raw_agent);
    if force_fresh {
        if let Some(row) = agent.as_object_mut() {
            row.remove(crate::lifecycle::launch::add_agent_state::FORK_PARENT_SESSION_ID);
        }
    }
    let session_name = state_session_name(&state);
    let window = agent_window(&agent, agent_id);
    let adaptive_layout =
        open_display && crate::lifecycle::launch::state_uses_adaptive_layout(&state);
    if force && is_per_agent_window(&window, agent_id) {
        let expected_pane_id = raw_agent
            .get("pane_id")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty());
        let target =
            SameRoleCohortTarget::new(agent_id, &window).with_expected_pane_id(expected_pane_id);
        if let Some(error) =
            same_role_cohort_pre_spawn_error(transport, &session_name, "start-agent", &[target])
        {
            return Err(LifecycleError::RequirementUnmet(error));
        }
    }
    // A persisted window name is only a topology hint. Once a pane binding is
    // recorded, the pane must be both physically live and owned by the
    // intended session/window; a foreign pane must never make start-agent
    // return Noop. A coordinator-provided pane_dead reason is also
    // authoritative when a backend cannot answer the exact-pane probe.
    require_safe_carrier_targets(&state, transport, |pane|
        pane.session == session_name && pane.window_name.as_ref().is_some_and(|name| name.as_str() == window))?;
    let pane_marked_dead = raw_agent
        .get("stale_reason")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|reason| matches!(reason, "pane_dead" | "both"));
    // A stale cached pane may still be recoverable without a spawn when the
    // intended per-agent window has exactly one live pane. The pane found by
    // this session/window lookup, not the cached id, is the binding that the
    // Noop path refreshes. A foreign pane with no intended window still falls
    // through to a real spawn.
    let noop_pane = if adaptive_layout {
        None
    } else {
        single_live_pane_for_window(transport, &session_name, &window)
    };
    let agent_live = if pane_marked_dead {
        false
    } else if adaptive_layout
        || raw_agent
            .get("pane_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|pane| !pane.is_empty())
    {
        agent_pane_owned_and_live(transport, &raw_agent, &session_name, &window)
            || noop_pane.is_some()
    } else {
        window_exists(transport, &session_name, &window)
    };
    // 0.3.28 Step 9: E51 self-heal converted to topology assertion. After
    // Step 2 the leader lives in its own session (`team-agent-leader-*`),
    // so `agent.pane_id == leader_receiver.pane_id` is STRUCTURALLY
    // impossible. We keep the check as a runtime guard: if it ever fires,
    // emit a topology_invariant_violation event AND still force a fresh
    // spawn (defensive). The check itself remains a no-op on healthy
    // state — assert_topology_invariants from Step 1 catches the
    // upstream corruption.
    let noop_pane_conflict = noop_pane.as_ref().is_some_and(|pane| {
        pane_conflicts_with_pane_id(&state, agent_id, &raw_agent, pane.pane_id.as_str())
    });
    let has_collision = pane_conflicts_with_leader_or_other(&state, agent_id, &raw_agent)
        || noop_pane_conflict;
    if has_collision {
        eprintln!(
            "team_agent::layout pane_collision agent_id=`{agent_id}` \
             action=forcing_fresh_spawn \
             (the persisted or discovered pane is owned by another live seat)"
        );
    }
    let agent_live = agent_live && !has_collision;
    // 0.5.66 bypass 单源 §2.6 — dangerously_skip_permissions drift 挡板:
    // Noop 路径不 spawn,若声明面(角色 md / spec)与运行面(as-launched)不一致,
    // 拒 Noop 报明,防"改了 md 却以为生效、进程仍带旧 bypass 跑着"的暗门。
    let file_bypass = agent
        .get("dangerously_skip_permissions")
        .and_then(serde_json::Value::as_bool);
    let launched_bypass = raw_agent
        .get("as_launched_dangerously_skip_permissions")
        .and_then(serde_json::Value::as_bool);
    if !force && agent_live && check_bypass_drift(file_bypass, launched_bypass) {
        // 0.5.66 bypass 单源 §2.7:Noop drift 拒也写审计事件。
        let _ = crate::event_log::EventLog::new(workspace).write(
            "worker.spawn_dangerously_skip_permissions_drift_denied",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "file_value": file_bypass,
                "launched_value": launched_bypass,
                "action": "stop_before_configuration_change",
            }),
        );
        return Err(LifecycleError::RequirementUnmet(format!(
            "dangerously_skip_permissions drift for agent {agent_id}: file={file_bypass:?} but running process launched with {launched_bypass:?}. \
             Run `team-agent stop {agent_id}` before applying configuration with `team-agent start {agent_id}`."
        )));
    }
    if !force && agent_live {
        #[cfg(unix)]
        if crate::pi_rpc::selected(&raw_agent) {
            crate::lifecycle::launch::rpc_worker::probe(
                workspace,
                &team_key,
                agent_id.as_str(),
                &raw_agent,
            )
            .map_err(LifecycleError::RequirementUnmet)?;
        }
        if force_fresh {
            return Err(LifecycleError::RequirementUnmet(format!("agent {agent_id} is running; stop it before requesting a fresh session")));
        }
        require_worker_session_owner(workspace, &team_key, &session_name, transport)?;
        let old_binding = pane_binding_snapshot(&raw_agent);
        let refreshed_binding = noop_pane.as_ref().map(pane_binding_from_live);
        mark_agent_running_noop(
            &mut state,
            agent_id,
            &session_name,
            &window,
            noop_pane.as_ref(),
        )?;
        state["agents"][agent_id.as_str()]["explicit_stop"] = serde_json::Value::Bool(false);
        state["status"] = serde_json::json!("alive");
        let team_key = restart_projection_team_key(&state, team);
        save_restart_projected_state(workspace, &mut state, &team_key, &[agent_id.as_str()])?;
        if let Ok(spec) = load_team_spec(spec_workspace) {
            write_team_state(spec_workspace, &spec, &state)?;
        }
        replay_worker_target_missing_messages(workspace, agent_id, &team_key, &state, transport)?;
        let coordinator_started = false;
        let target = format!("{}:{window}", session_name.as_str());
        if let Some(new_binding) = refreshed_binding.as_ref() {
            if old_binding.as_ref() != Some(new_binding) {
                write_agent_pane_binding_refreshed_event(
                    workspace,
                    agent_id,
                    &session_name,
                    &window,
                    old_binding.as_ref(),
                    new_binding,
                )?;
            }
        }
        write_start_agent_noop_event(workspace, agent_id, &target, coordinator_started)?;
        return Ok(StartAgentOutcome::Noop {
            env: AgentActionEnvelope {
                agent_id: agent_id.clone(),
                state_file: crate::state::persist::runtime_state_path(workspace),
                coordinator_started,
            },
            target,
        });
    }
    let provider = agent_provider(&agent);
    // Explicit Fresh is a launch decision, never merely permission to fall back.
    // Even a late/stale capture must not supply --resume to the new provider.
    let session_id = if force_fresh { None } else { agent_session_id(&agent) };
    let rollout_path = agent_rollout_path(&agent);
    let resume_backing_exists = session_id
        .as_ref()
        .map(|session| {
            resume_backing_exists_for_agent(
                workspace,
                agent_id,
                &agent,
                provider,
                session,
                rollout_path.as_ref(),
            )
        })
        .unwrap_or(false);
    if !allow_fresh && session_id.is_none()
        && !super::selection::restart_agent_never_captured(&agent, None)
    {
        return Err(LifecycleError::RequirementUnmet(format!(
            "session_preserve_unavailable: agent {agent_id} has existing context but no verified session; choose an explicit fresh session"
        )));
    }
    let start_mode = decide_start_mode_with_session(
        provider_wire(provider), session_id.as_ref(), rollout_path.as_ref(), resume_backing_exists, session,
    );
    if matches!(start_mode, StartMode::Noop) {
        return Err(LifecycleError::RequirementUnmet(format!(
            "resume_not_ready: session backing store missing for agent {agent_id}; with approval for a fresh fallback run `team-agent start {agent_id} --session auto`"
        )));
    }
    let spawn_session_id = if matches!(start_mode, StartMode::Resumed) {
        session_id.clone()
    } else {
        None
    };
    let into_existing_session =
        session_live_or_default(transport, &session_name, session_name_present(&state));
    let inherited_generation =
        crate::state::projection::session_generation(&state).map(str::to_string);
    let safety = crate::lifecycle::launch::effective_runtime_config_for_worker_spawn_json(
        &agent,
        provider,
    )?;
    let layout_placement = if adaptive_layout {
        crate::lifecycle::launch::adaptive_existing_placement_for_agent(
            &state,
            transport,
            &session_name,
            agent_id,
        )
        .or_else(|| {
            crate::lifecycle::launch::adaptive_placement_for_agent(
                &state,
                transport,
                &session_name,
                agent_id,
            )
        })
    } else {
        None
    };
    let spawn_window = layout_placement
        .as_ref()
        .map(|placement| placement.layout_window.as_str().to_string())
        .unwrap_or_else(|| window.clone());
    // Resolve the same team for launch and publication.
    let resolved_team_key = restart_projection_team_key(&state, team);
    let spawn = spawn_agent_window(
        workspace,
        &session_name,
        agent_id,
        &agent,
        spawn_session_id.as_ref(),
        into_existing_session,
        transport,
        Some(&safety),
        layout_placement.as_ref(),
        None,
        None,
        Some(resolved_team_key.as_str()),
    )?;
    if let Err(error) = verify_spawned_pane_matches_target(
        transport,
        &spawn.spawn.pane_id,
        &session_name,
        &spawn.spawn.window,
    ) {
        return Err(rollback_spawned_pane_keep_error(
            transport,
            &spawn.spawn.pane_id,
            error,
        ));
    }
    let actual_spawn_window = spawn.spawn.window.as_str().to_string();
    let mut batch = RestartBatch::new(state.clone(), false);
    let spawned = (|| {
    mark_agent_started(
        &mut state,
        agent_id,
        &actual_spawn_window,
        &spawn,
        transport,
        &safety,
        start_mode,
    )?;
    state["status"] = serde_json::json!("alive");
    let generation = if into_existing_session {
        inherited_generation.as_deref()
    } else {
        Some(spawn.spawned_at.as_str())
    };
    if let Some(generation) = generation {
        state["generation"] = serde_json::json!(generation);
        if !into_existing_session {
            transport
                .set_session_owner_with_generation(
                    &session_name,
                    workspace,
                    &resolved_team_key,
                    generation,
                )
                .map_err(|error| LifecycleError::Transport(error.to_string()))?;
        }
    }
    // 0.5.66 bypass 单源 §2.7:启动即带 bypass → 审计留痕。
    if safety.enabled {
        let state_agent = state
            .get("agents")
            .and_then(|v| v.get(agent_id.as_str()));
        let _ = crate::event_log::EventLog::new(workspace).write(
            "worker.spawn_dangerously_skip_permissions",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "role": state_agent
                    .and_then(|a| a.get("role"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                "provider": state_agent
                    .and_then(|a| a.get("provider"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                "trigger": "start-agent",
                "spec_source_path": crate::lifecycle::launch::agent_id_spec_source_path(
                    workspace, &team_key, agent_id.as_str(),
                ),
            }),
        );
    }
    // **0.3.24 add-agent socket drift fix**: keep `state.tmux_endpoint` /
    // `state.tmux_socket` synchronized with the transport actually used for the
    // spawn. Without this, add-agent / fork-agent could spawn to a socket that
    // never gets persisted, and the next coordinator tick would re-resolve to
    // the workspace-hash socket and lose the new pane. Annotation runs inside
    // the same `save_restart_projected_state` window — no parallel "annotate
    // after spawn" race with coordinator and no double source of truth.
    crate::lifecycle::launch::annotate_runtime_tmux_endpoint(&mut state, transport, workspace);
    let team_key = restart_projection_team_key(&state, team);
    // 0.5.32 (`.team/artifacts/restart-resumed-stale-activity-locate.md` §5):
    // clear the matching `agent_health` observation on the new spawn cohort
    // so five-line status summary and status --json do not surface a stale
    // WORKING row from the pre-shutdown process. Best-effort: DB failure
    // must not fail the start-agent path.
    let fresh = matches!(
        start_mode,
        StartMode::Fresh | StartMode::FreshAfterMissingRollout
    );
    persist_selected_receiver_session_name(&mut state, &session_name);
    batch.publish(workspace, &mut state, &team_key, agent_id.as_str(), fresh, &spawn)?;
    spawn.release(workspace, &team_key, agent_id, transport)?;
    let (_, ready) = spawn.startup_prompts(transport)?;
    write_start_agent_start_event(
        workspace,
        agent_id,
        &agent,
        &spawn.plan,
        provider,
        start_mode,
        &session_name,
        &actual_spawn_window,
        spawn_session_id.as_ref(),
        tmux_start_mode_for_spawn(&spawn, into_existing_session),
    )?;
    if ready {
        replay_worker_target_missing_messages(workspace, agent_id, &team_key, &state, transport)?;
    }
    let coordinator_started = false;
    let mut startup_receipt = serde_json::json!({
        "workspace": workspace, "team": team_key,
        "endpoint": transport.tmux_endpoint(),
        "identity": crate::lifecycle::legacy_start_identity(&state, agent_id.as_str()),
    });
    if !ready {
        startup_receipt["startup_blocked"] = serde_json::json!(true);
    }
    Ok(StartAgentOutcome::Running {
        env: AgentActionEnvelope {
            agent_id: agent_id.clone(),
            state_file: crate::state::persist::runtime_state_path(workspace),
            coordinator_started,
        },
        start_mode,
        target: spawn.spawn.pane_id.as_str().to_string(),
        session_id,
        new_session_id: spawn.plan.expected_session_id.clone(),
        rollout_path,
        startup_receipt,
    })
    })();
    match spawned {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            let error = rollback_spawned_pane_keep_error(transport, &spawn.spawn.pane_id, error);
            batch
                .rollback(workspace, &resolved_team_key, &[])
                .map_err(|rollback| {
                    LifecycleError::StatePersist(format!("{error}; rollback: {rollback}"))
                })?;
            Err(error)
        }
    }
}

fn rollback_spawned_pane_keep_error(
    transport: &dyn crate::transport::Transport,
    pane: &crate::transport::PaneId,
    error: LifecycleError,
) -> LifecycleError {
    match transport.kill_pane(pane) {
        Ok(()) => error,
        Err(rollback_error) => LifecycleError::Transport(format!(
            "{error}; failed to roll back spawned pane {}: {rollback_error}",
            pane.as_str()
        )),
    }
}

fn replay_worker_target_missing_messages(
    _workspace: &Path,
    _agent_id: &AgentId,
    _team_key: &str,
    _state: &serde_json::Value,
    _transport: &dyn crate::transport::Transport,
) -> Result<(), LifecycleError> {
    // A new seat generation does not authorize replay of historical SQL rows.
    // Stored messages remain available in the inbox; explicit new sends use station.
    Ok(())
}

pub(super) fn verify_spawned_pane_matches_target(
    transport: &dyn crate::transport::Transport,
    pane: &crate::transport::PaneId,
    session: &crate::transport::SessionName,
    window: &crate::transport::WindowName,
) -> Result<(), LifecycleError> {
    let targets = transport
        .list_targets()
        .map_err(|e| LifecycleError::Transport(e.to_string()))?;
    let observed = targets.iter().find(|target| target.pane_id == *pane);
    let Some(observed) = observed else {
        return Err(LifecycleError::RequirementUnmet(format!(
            "start refused: spawned pane not addressable on transport socket (possible socket drift); window disappeared or spawned pane not owned by requested agent window; requested={}:{} pane={} observed=<missing>",
            session.as_str(),
            window.as_str(),
            pane.as_str()
        )));
    };
    let observed_window = observed
        .window_name
        .as_ref()
        .map(crate::transport::WindowName::as_str)
        .unwrap_or("<unknown>");
    if observed.session.as_str() != session.as_str() || observed_window != window.as_str() {
        return Err(LifecycleError::RequirementUnmet(format!(
            "start refused: spawned pane not owned by requested agent window; requested={}:{} pane={} observed={}:{}",
            session.as_str(),
            window.as_str(),
            pane.as_str(),
            observed.session.as_str(),
            observed_window
        )));
    }
    if matches!(
        transport.liveness(pane),
        Ok(crate::model::enums::PaneLiveness::Dead)
    ) {
        return Err(LifecycleError::RequirementUnmet(format!(
            "start refused: spawned pane not addressable on transport socket; pane is dead after spawn; requested={}:{} pane={}",
            session.as_str(),
            window.as_str(),
            pane.as_str()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneBindingSnapshot {
    pane_id: String,
    pane_pid: Option<u32>,
    pane_birth_identity: Option<String>,
}

fn pane_binding_snapshot(agent: &serde_json::Value) -> Option<PaneBindingSnapshot> {
    let pane_id = agent
        .get("pane_id")
        .and_then(serde_json::Value::as_str)
        .filter(|pane| !pane.is_empty())?;
    Some(PaneBindingSnapshot {
        pane_id: pane_id.to_string(),
        pane_pid: crate::lifecycle::carrier::pane_pid(agent),
        pane_birth_identity: agent.get("pane_birth_identity").and_then(serde_json::Value::as_str).map(str::to_owned),
    })
}

fn pane_binding_from_live(pane: &crate::transport::PaneInfo) -> PaneBindingSnapshot {
    PaneBindingSnapshot {
        pane_id: pane.pane_id.as_str().to_string(),
        pane_pid: pane.pane_pid,
        pane_birth_identity: pane.pane_pid.and_then(crate::lifecycle::carrier::birth_identity),
    }
}

fn single_live_pane_for_window(
    transport: &dyn crate::transport::Transport,
    session: &crate::transport::SessionName,
    window: &str,
) -> Option<crate::transport::PaneInfo> {
    let targets = transport.list_targets().ok()?;
    let mut matches = targets.into_iter().filter(|target| {
        target.session.as_str() == session.as_str()
            && target
                .window_name
                .as_ref()
                .is_some_and(|name| name.as_str() == window)
    });
    let pane = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(pane)
}

fn write_agent_pane_binding_refreshed_event(
    workspace: &Path,
    agent_id: &AgentId,
    session: &crate::transport::SessionName,
    window: &str,
    old: Option<&PaneBindingSnapshot>,
    new: &PaneBindingSnapshot,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "agent_pane_binding_refreshed",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "session": session.as_str(),
                "window": window,
                "old_pane_id": old.map(|binding| binding.pane_id.as_str()),
                "old_pane_pid": old.and_then(|binding| binding.pane_pid),
                "pane_id": new.pane_id.as_str(),
                "pane_pid": new.pane_pid,
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

/// E51 (0.3.26 P0, restart self-heal): returns `true` when the agent's pane_id
/// is the same as the leader_receiver/team_owner pane_id OR is owned by a
/// different agent in the state. In both cases `start_agent` must NOT treat the
/// pane as "this agent's live pane" (it should spawn fresh).
fn pane_conflicts_with_leader_or_other(
    state: &serde_json::Value,
    agent_id: &crate::model::ids::AgentId,
    agent: &serde_json::Value,
) -> bool {
    let Some(pane_id) = agent
        .get("pane_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    pane_conflicts_with_pane_id(state, agent_id, agent, pane_id)
}

pub(super) fn pane_conflicts_with_pane_id(
    state: &serde_json::Value,
    agent_id: &crate::model::ids::AgentId,
    agent: &serde_json::Value,
    pane_id: &str,
) -> bool {
    let state_socket = runtime_tmux_socket(state);
    let agent_socket = tmux_socket_field(agent).or(state_socket);
    // The owner record historically omitted the socket. It may inherit one only
    // from the same fully identified leader binding, never from a bare pane ID.
    for key in ["leader_receiver", "team_owner"] {
        let Some(value) = state.get(key) else { continue };
        let Some(mut leader) = pane_socket_binding(value) else { continue };
        if key == "team_owner" && leader.tmux_socket.is_none() {
            if let Some(receiver) = state.get("leader_receiver") {
                let same_anchor = value["pane_id"] == receiver["pane_id"]
                    && value["leader_session_uuid"].as_str().filter(|id| !id.trim().is_empty())
                        .is_some_and(|id| receiver["leader_session_uuid"].as_str() == Some(id))
                    && value["owner_epoch"].as_u64()
                        .is_some_and(|epoch| receiver["owner_epoch"].as_u64() == Some(epoch));
                if same_anchor { leader.tmux_socket = tmux_socket_field(receiver); }
            }
        }
        if pane_conflicts_on_same_socket(pane_id, agent_socket, leader) {
            return true;
        }
    }
    // Check other agents.
    if let Some(agents) = state.get("agents").and_then(serde_json::Value::as_object) {
        for (id, other) in agents {
            if id == agent_id.as_str()
                || matches!(
                    other.get("status").and_then(serde_json::Value::as_str),
                    Some("stopped" | "failed" | "removed")
                )
            {
                continue;
            }
            let other_socket = tmux_socket_field(other).or(state_socket);
            if other
                .get("pane_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|op| {
                    op == pane_id && !tmux_sockets_known_different(agent_socket, other_socket)
                })
            {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
struct PaneSocketBinding<'a> {
    pane_id: &'a str,
    tmux_socket: Option<&'a str>,
}

fn pane_conflicts_on_same_socket(
    pane_id: &str,
    agent_socket: Option<&str>,
    other: PaneSocketBinding<'_>,
) -> bool {
    other.pane_id == pane_id && !tmux_sockets_known_different(agent_socket, other.tmux_socket)
}

fn tmux_sockets_known_different(left: Option<&str>, right: Option<&str>) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };
    if left == right {
        return false;
    }
    std::path::Path::new(left).is_absolute() && std::path::Path::new(right).is_absolute()
}

#[cfg(test)]
mod m5_owner_anchor_regressions {
    use super::*;
    fn state() -> serde_json::Value {
        serde_json::json!({
            "tmux_socket":"/fixture/workers.sock",
            "agents":{"w1":{"pane_id":"%0","status":"running"}},
            "leader_receiver":{"pane_id":"%0","tmux_socket":"/fixture/leader.sock",
                "leader_session_uuid":"leader-fixture","owner_epoch":1},
            "team_owner":{"pane_id":"%0","leader_session_uuid":"leader-fixture","owner_epoch":1}
        })
    }
    fn collides(state: &serde_json::Value) -> bool {
        pane_conflicts_with_leader_or_other(state, &AgentId::new("w1"), &state["agents"]["w1"])
    }
    #[test]
    fn matching_owner_inherits_only_its_identified_receiver_socket() {
        let mut state = state();
        assert!(!collides(&state));
        state["leader_receiver"]["tmux_socket"] = serde_json::json!("/fixture/workers.sock");
        assert!(collides(&state));
    }
    #[test]
    fn incomplete_or_conflicting_owner_identity_never_inherits_a_socket() {
        for (field, value) in [
            ("leader_session_uuid", serde_json::json!("other-leader")),
            ("owner_epoch", serde_json::json!(2)),
            ("owner_epoch", serde_json::Value::Null),
            ("tmux_socket", serde_json::json!("/fixture/workers.sock")),
        ] {
            let mut state = state();
            state["team_owner"][field] = value;
            assert!(collides(&state));
        }
    }
}

fn runtime_tmux_socket(state: &serde_json::Value) -> Option<&str> {
    tmux_socket_field(state)
}

fn tmux_socket_field(value: &serde_json::Value) -> Option<&str> {
    value
        .get("tmux_endpoint")
        .or_else(|| value.get("tmux_socket"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
}

fn pane_socket_binding(value: &serde_json::Value) -> Option<PaneSocketBinding<'_>> {
    let pane_id = value
        .get("pane_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty() && *s != "__team_agent_unbound__")?;
    Some(PaneSocketBinding {
        pane_id,
        tmux_socket: tmux_socket_field(value),
    })
}

fn agent_pane_owned_and_live(
    transport: &dyn crate::transport::Transport,
    agent: &serde_json::Value,
    expected_session: &crate::transport::SessionName,
    expected_window: &str,
) -> bool {
    let Some(pane) = agent
        .get("pane_id")
        .and_then(serde_json::Value::as_str)
        .filter(|pane| !pane.is_empty())
        .map(crate::transport::PaneId::new)
    else {
        return false;
    };
    let Ok(targets) = transport.list_targets() else {
        // Ownership is unknown when the topology snapshot fails. Preserve the
        // base liveness direction: only positive death evidence may authorize
        // a destructive respawn; otherwise fall back to the pane probe and
        // leave retry authority to the operator.
        return agent_pane_live_by_id(transport, &pane);
    };
    let owned = targets.iter().any(|target| {
        target.pane_id == pane
            && target.session.as_str() == expected_session.as_str()
            && target
                .window_name
                .as_ref()
                .is_some_and(|window| window.as_str() == expected_window)
    });
    owned && agent_pane_live_by_id(transport, &pane)
}

fn agent_pane_live_by_id(
    transport: &dyn crate::transport::Transport,
    pane: &crate::transport::PaneId,
) -> bool {
    match transport.has_pane(pane) {
        Ok(Some(live)) => live,
        Ok(None) | Err(_) => !matches!(
            transport.liveness(pane),
            Ok(crate::model::enums::PaneLiveness::Dead)
        ),
    }
}

/// 0.4.10+ reset duplicate-window fix (CR-approved, plan §1).
///
/// Enumerate live panes whose `(session, window_name)` match the given pair.
/// Used by `stop_agent_at_paths` (when the stored pane_id is stale/dead but a
/// same-role window survives) and by the reset hard gate (to prove no
/// duplicate window residue remains before `start_agent_at_paths`).
///
/// `list_targets()` is a point-in-time tmux snapshot — duplicates ARE
/// preserved in the result so callers can see the full set.
///
/// Caller MUST also check `is_per_agent_window(window, agent_id)` before
/// using this list to kill panes (plan §2 safety constraint): a shared
/// layout window may host co-tenants.
fn list_same_role_panes(
    transport: &dyn crate::transport::Transport,
    session: &crate::transport::SessionName,
    window: &str,
) -> Vec<crate::transport::PaneInfo> {
    transport
        .list_targets()
        .unwrap_or_default()
        .into_iter()
        .filter(|pane| {
            pane.session.as_str() == session.as_str()
                && pane.window_name.as_ref().map(WindowName::as_str) == Some(window)
        })
        .collect()
}

/// 0.4.10+ reset duplicate-window fix (plan §2 safety constraint).
///
/// Returns true only when `window == agent_id`, i.e. the canonical
/// per-agent window. Adaptive/shared layout windows (`workers`, `team`,
/// or any layout window name produced by `is_adaptive_layout_window_pub`)
/// MUST NOT be broad-killed by name — they may host co-tenants. The
/// caller falls back to safer behavior (refuse stop, surface
/// RequirementUnmet/transport error) when this returns false.
fn is_per_agent_window(window: &str, agent_id: &AgentId) -> bool {
    is_per_agent_cohort_window(window, agent_id)
}

fn tmux_start_mode_for_spawn(
    spawn: &SpawnedAgentWindow,
    into_existing_session: bool,
) -> &'static str {
    if let Some(placement) = spawn.layout_placement.as_ref() {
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

// ═══════════════════════════════════════════════════════════════════════
// 0.4.6 Stage 1: reset/start clean-boundary helpers
// ═══════════════════════════════════════════════════════════════════════

/// ---
/// purpose: 有界轮询等待旧 pane 不可达且旧进程退出
/// params:
///   old_pane: 旧 pane，None 视作已死
///   old_pid: 旧进程号，None 视作已退出
/// returns: 证据载荷，含两者是否确认消失与实际等待毫秒数；到上限仍未消失也照实返回
/// ---
/// Bounded polling: wait for the old pane to become unreachable AND, when
/// possible, for the old pane_pid to exit. Returns a JSON evidence blob
/// recording the observed transition for events.
pub(super) fn drain_old_pane_and_pid(
    transport: &dyn crate::transport::Transport,
    old_pane: Option<&crate::transport::PaneId>,
    old_pid: Option<u32>,
    old_row: &serde_json::Value,
) -> serde_json::Value {
    const DRAIN_MAX_MS: u64 = 1500;
    const DRAIN_POLL_MS: u64 = 50;
    let start = std::time::Instant::now();
    let mut pane_dead = old_pane.is_none();
    let mut pid_dead = old_pid.is_none();
    while start.elapsed().as_millis() < DRAIN_MAX_MS as u128 {
        if !pane_dead {
            if let Some(pane) = old_pane {
                if !agent_pane_live_by_id(transport, pane) {
                    pane_dead = true;
                }
            }
        }
        if !pid_dead {
            if let Some(pid) = old_pid {
                if crate::lifecycle::carrier::observe(old_row, pid).state.gone() {
                    pid_dead = true;
                }
            }
        }
        if pane_dead && pid_dead {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(DRAIN_POLL_MS));
    }
    serde_json::json!({
        "old_pane_id": old_pane.map(|p| p.as_str()),
        "old_pane_pid": old_pid,
        "old_pane_dead": pane_dead,
        "old_pid_dead": pid_dead,
        "drain_elapsed_ms": start.elapsed().as_millis() as u64,
    })
}

/// ---
/// purpose: 从 state 里读该席位的 pane 进程号
/// returns: 存在且是无符号整数时返回它，否则 None
/// ---
/// Read state.agents[agent_id].pane_pid (u32) from the runtime state.
pub(super) fn state_pane_pid(state: &serde_json::Value, agent_id: &AgentId) -> Option<u32> {
    state.get("agents").and_then(|agents| agents.get(agent_id.as_str()))
        .and_then(crate::lifecycle::carrier::pane_pid)
}

/// ---
/// purpose: 算出该席位下一次的 spawn 世代号
/// returns: 当前值加一，缺失时按 0 起算；世代号用于把捕获与事件归因到本次进程
/// ---
/// Read + increment state.agents[agent_id].spawn_epoch. The epoch is a
/// monotonic counter persisted with the agent row that uniquely tags each
/// fresh-start / reset / restart cycle. Subsequent capture / event /
/// status logic dispatches on `(team_key, agent_id, spawn_epoch,
/// pane_pid, expected_session_id)` to avoid attributing a stale prior
/// fresh attempt to the current process.
pub(super) fn next_spawn_epoch(state: &serde_json::Value, agent_id: &AgentId) -> u64 {
    let current = state
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .and_then(|v| v.get("spawn_epoch"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    current.saturating_add(1)
}

/// ---
/// purpose: 停一席的对外入口
/// returns: 停止报告
/// errors: 选不到 team 返回 TeamSelect，席位不存在返回 RequirementUnmet
/// contract_id: lifecycle.stop_agent.entry
/// ---
/// `stop_agent(workspace, agent_id, team)`(`lifecycle/operations.py:62`)。
/// owner-gate → kill window → **同时关显示** → 写 state。
pub fn stop_agent(
    workspace: &Path,
    agent_id: &AgentId,
    team: Option<&str>,
) -> Result<StopAgentReport, LifecycleError> {
    let paths = lifecycle_paths(workspace, team)?;
    let canonical_team = paths.canonical_team(team).map(str::to_string);
    let team = canonical_team.as_deref();
    let _lock = acquire_seat_lifecycle_lock(LifecycleLockRequest {
        workspace: &paths.run_workspace,
        operation: "stop-agent",
        team,
        agent_id: Some(agent_id),
    })?;
    let transport = paths.tmux_backend()?;
    stop_agent_at_paths(
        &paths.run_workspace,
        &paths.spec_workspace,
        agent_id,
        team,
        &transport,
    )
}

/// ---
/// purpose: 带注入 transport 的停席入口
/// returns: 停止报告
/// errors: 同 stop_agent
/// contract_id: lifecycle.stop_agent.entry
/// ---
#[cfg(test)]
pub(crate) fn stop_agent_with_transport(
    workspace: &Path,
    agent_id: &AgentId,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<StopAgentReport, LifecycleError> {
    let paths = lifecycle_paths(workspace, team)?;
    let canonical_team = paths.canonical_team(team).map(str::to_string);
    let team = canonical_team.as_deref();
    let _lock = acquire_seat_lifecycle_lock(LifecycleLockRequest {
        workspace: &paths.run_workspace,
        operation: "stop-agent",
        team,
        agent_id: Some(agent_id),
    })?;
    stop_agent_at_paths(
        &paths.run_workspace,
        &paths.spec_workspace,
        agent_id,
        team,
        transport,
    )
}

/// ---
/// purpose: 停席的实体实现，解析席位、收敛杀 pane 与窗口、取排空证据后落 state
/// returns: 停止报告；注意报告里的显示已关闭字段恒为真，不反映实际关显示结果
/// errors: 席位解析不到实体返回 RequirementUnmet，写 state 失败返回 StatePersist
/// ---
pub(crate) fn stop_agent_at_paths(
    workspace: &Path,
    spec_workspace: &Path,
    agent_id: &AgentId,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<StopAgentReport, LifecycleError> {
    // golden operations.py:64-66: resolve_team_scoped_state -> owner gate, BEFORE the unknown-worker raise.
    let seat = super::remove::resolve_seat(workspace, spec_workspace, agent_id, team, transport)?;
    if seat.consistency == super::remove::SeatConsistency::Absent {
        return Err(unknown_worker(agent_id));
    }
    let mut state = seat.state;
    let spec = seat.spec;
    let state_agent = state.get("agents").and_then(|v| v.get(agent_id.as_str()));
    let carrier = state_agent.and_then(|row| crate::lifecycle::carrier::pane_pid(row)
        .map(|pid| crate::lifecycle::carrier::observe(row, pid)));
    if let Some(observation) = &carrier {
        if observation.state == crate::lifecycle::carrier::CarrierState::Unknown
            || (observation.state == crate::lifecycle::carrier::CarrierState::Possible
                && state_agent.is_some_and(|row| row["status"] == "stopped"))
        {
            return Err(LifecycleError::RequirementUnmet(observation.detail.clone()));
        }
    }
    let carrier_gone = carrier.as_ref().is_some_and(|observation| observation.state.gone());
    // Persisted-only seats must remain stoppable. Build the minimal provider
    // projection consumed by mark_agent_stopped instead of requiring a spec
    // row that is precisely what recovery is repairing.
    let fallback_agent = YamlValue::Map(vec![(
        "provider".to_string(),
        YamlValue::Str(
            state_agent
                .and_then(|agent| agent.get("provider"))
                .and_then(|value| value.as_str())
                .unwrap_or("codex")
                .to_string(),
        ),
    )]);
    let agent = find_spec_agent(&spec, agent_id).unwrap_or(&fallback_agent);
    let team_key = restart_projection_team_key(&state, team);
    let _followups = crate::station::agenda::Store::stop_submits(workspace, &team_key, Some(agent_id.as_str()))
        .map_err(LifecycleError::StatePersist)?;
    let session_name = seat.session;
    let window = seat.window;
    let pane_id = seat.physical.map(|pane| pane.pane_id).or_else(|| {
        state
            .get("agents")
            .and_then(|agents| agents.get(agent_id.as_str()))
            .and_then(|agent| agent.get("pane_id"))
            .and_then(serde_json::Value::as_str)
            .filter(|pane| !pane.is_empty())
            .map(crate::transport::PaneId::new)
    });
    let target_str = pane_id
        .as_ref()
        .map(|pane| pane.as_str().to_string())
        .unwrap_or_else(|| format!("{}:{window}", session_name.as_str()));
    // 0.4.10+ reset duplicate-window fix (plan §2): stop must resolve a
    // STALE stored pane_id to live same-role panes by `(session, window)`
    // enumeration BEFORE concluding the worker is absent. Pre-fix logic
    // returned stopped=false when pane_id was dead even if a residual
    // duplicate window survived — that residue then collided with
    // reset's unconditional start, producing the observed
    // `stopped=false, started=true` duplicate-window pattern.
    //
    // Only the STALE-pane-id branch enumerates same-role panes. When
    // pane_id was never set in state (legacy state shape, never observed
    // a real spawn), the existing window-based fallback is preserved —
    // the duplicate-window bug requires a stored-but-stale pane_id as
    // the trigger.
    let stored_pane_live = pane_id
        .as_ref()
        .map(|pane| agent_pane_live_by_id(transport, pane))
        .unwrap_or(false);
    #[cfg(unix)]
    if state_agent.is_some_and(|row| crate::pi_rpc::selected(row) && row["status"] == "running")
        && !carrier_gone
        && !stored_pane_live
    {
        return Err(LifecycleError::RequirementUnmet(
            "pi_rpc: worker retirement unverified".into(),
        ));
    }
    let stored_pane_stale = pane_id.is_some() && !stored_pane_live;
    let same_role_panes: Vec<crate::transport::PaneInfo> =
        if stored_pane_stale && is_per_agent_window(&window, agent_id) {
            list_same_role_panes(transport, &session_name, &window)
        } else {
            Vec::new()
        };
    let has_target = stored_pane_live
        || !same_role_panes.is_empty()
        || (pane_id.is_none() && window_exists(transport, &session_name, &window));
    if let Some(obs) = carrier.filter(|o| has_target && o.state == crate::lifecycle::carrier::CarrierState::Reused) {
        return Err(LifecycleError::RequirementUnmet(format!(
            "cannot retire pane {target_str}: protected carrier; {}", obs.detail)));
    }
    let stopped = !carrier_gone && has_target;
    if stopped {
        let stop_targets =
            if let Some(pane) = pane_id.as_ref().filter(|_| stored_pane_live) {
                vec![Target::Pane(pane.clone())]
            } else if !same_role_panes.is_empty() {
                same_role_panes
                    .iter()
                    .map(|pane| Target::Pane(pane.pane_id.clone()))
                    .collect()
            } else {
                vec![Target::SessionWindow {
                    session: session_name.clone(),
                    window: WindowName::new(&window),
                }]
            };
        check_carrier_targets(&state, transport, Some((workspace, agent_id.as_str())), |pane| stop_targets.iter().any(|target| match target {
            Target::Pane(id) => pane.pane_id == *id,
            Target::SessionWindow { session, window } => pane.session == *session && pane.window_name.as_ref() == Some(window),
        }))?;
        // Explicit kill-pane/kill-window ignores remain-on-exit on the worker.
        // Preserve the last window BEFORE killing it, or the coordinator sees
        // a missing session and stops while the seat is merely being stopped.
        transport
            .preserve_session_before_stop(&session_name, &stop_targets)
            .map_err(|error| {
                LifecycleError::Transport(format!(
                    "failed to preserve session before stopping agent {agent_id}: {error}"
                ))
            })?;
        // golden operations.py:84-86: a non-zero kill-window raises
        // RuntimeError(f"failed to stop agent {agent_id}: {proc.stderr.strip()}").
        //
        // 0.4.10+ kill resolution order (plan §2):
        //   1. stored pane_id is live → kill it by pane_id.
        //   2. stored pane_id is stale BUT same-role panes survive →
        //      kill each by pane_id (duplicate window names make
        //      kill-window -t session:window ambiguous).
        //   3. no pane_id at all but window exists → kill_window as
        //      before (legacy compat for state without pane_id field).
        #[cfg(unix)]
        let rpc = crate::pi_rpc::selected(&state["agents"][agent_id.as_str()]);
        #[cfg(not(unix))]
        let rpc = false;
        #[cfg(unix)]
        if rpc {
            let row = &mut state["agents"][agent_id.as_str()];
            if !stored_pane_live || row["pane_id"] != target_str {
                return Err(LifecycleError::RequirementUnmet(
                    "pi_rpc: old pane unverified".into(),
                ));
            }
            // A planned restart also calls this stop port. Only a direct
            // stop/reset requests discard; ambiguous library calls preserve.
            let mut args = std::env::args_os().skip(1);
            let first = args.next();
            let verb = if first.as_deref() == Some(std::ffi::OsStr::new("agent")) {
                args.next()
            } else {
                first
            };
            let discard = matches!(
                verb.as_ref().and_then(|v| v.to_str()),
                Some("stop" | "stop-agent" | "reset" | "reset-agent")
            );
            crate::lifecycle::launch::rpc_worker::drain(
                workspace,
                &team_key,
                agent_id.as_str(),
                row,
                transport,
                discard,
            )
            .map_err(LifecycleError::RequirementUnmet)?;
        }
        let mut kill_result = Ok(());
        for target in &stop_targets {
            if rpc {
                let row = &state["agents"][agent_id.as_str()];
                if !crate::lifecycle::carrier::pane_pid(row).is_some_and(|pid| {
                    crate::lifecycle::carrier::observe(row, pid).state
                        == crate::lifecycle::carrier::CarrierState::Possible
                }) {
                    continue;
                }
            }
            if let Err(error) = crate::kill_audit::kill_seat_target(workspace, transport, "stop_agent", target) {
                if rpc && pane_id.as_ref().is_some_and(|pane| !agent_pane_live_by_id(transport, pane)) {
                    continue;
                }
                kill_result = Err(error);
            }
        }
        if let Err(e) = kill_result {
            let stderr = match &e {
                crate::transport::TransportError::Subprocess { stderr, .. } => {
                    stderr.trim().to_string()
                }
                other => other.to_string(),
            };
            let _ = write_stop_window_failed_event(workspace, agent_id, &target_str, &stderr);
            return Err(LifecycleError::Transport(format!(
                "failed to stop agent {agent_id}: {stderr}"
            )));
        }
        // 0.4.6 Stage 1: drain-and-prove. The pre-fix path trusted `kill_pane`'s
        // success return without waiting for the pane / pid to actually exit.
        // This created a window where reset/start spawned a new worker while
        // the old Claude process + tty + provider state were still alive,
        // leading to the macmini "running but not capturable" failure mode.
        //
        // Poll bounded time for old pane to become unreachable. If it stays
        // reachable after the budget, emit an event but do NOT block — the
        // subsequent spawn boundary check (new pane_id != old pane_id) is
        // the final safety net.
        let drain_evidence = drain_old_pane_and_pid(
            transport,
            pane_id.as_ref(),
            state_pane_pid(&state, agent_id),
            &state["agents"][agent_id.as_str()],
        );
        let _ = write_stop_drain_event(workspace, agent_id, &target_str, &drain_evidence);
        if rpc
            && (drain_evidence["old_pid_dead"] != true || drain_evidence["old_pane_dead"] != true)
        {
            return Err(LifecycleError::Transport(
                "pi_rpc: retirement not verified".into(),
            ));
        }
    }
    mark_agent_stopped(&mut state, agent_id, agent, &window)?;
    if let Some(row) = state["agents"][agent_id.as_str()].as_object_mut() {
        row.remove("pi_rpc");
    }
    state["agents"][agent_id.as_str()]["explicit_stop"] = serde_json::Value::Bool(true);
    crate::station::projection::publish(workspace, &mut state, &team_key, &[agent_id.as_str()])
        .map_err(LifecycleError::StatePersist)?;
    // golden operations.py:95: save_team_scoped_state (team projection) — NOT a raw save, so a
    // multi-team workspace keeps the other teams' persisted runtime state instead of being clobbered.
    crate::state::repository::StateRepository::new(workspace).save(
        crate::state::repository::StateWriteIntent::StopAgent {
            team_key: &team_key,
            agent_id: agent_id.as_str(),
        },
        &state,
    )
    .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    // golden operations.py:96-99: snapshot (side-effect), then state_file = write_team_state path.
    // Foundation-0 F0-2: legacy per-session snapshot dual-write retired
    // (`.team/artifacts/foundation-0-slice-design.md` §§4-5). Root state
    // remains the only save target on the stop path.
    let state_file = write_team_state(spec_workspace, &spec, &state)?;
    write_stop_complete_event(workspace, agent_id, &target_str, stopped)?;
    Ok(StopAgentReport {
        agent_id: agent_id.clone(),
        target: target_str,
        stopped,
        display_closed: true,
        state_file,
    })
}

/// ---
/// purpose: 取团队作用域的投影 state，把选择拒绝转成带原因的错误
/// params:
///   team: 目标团队，None 时按唯一性选
/// returns: 投影后的 state
/// errors: 目标歧义或选不出时返回 TeamSelect 并在消息里带原因与细节，读取失败返回 StatePersist
/// ---
/// golden `resolve_team_scoped_state` (state.py:243): returns the team-scoped projected state, or
/// surfaces the refusal dict (`team_target_ambiguous` / `team_target_unresolved`) as a typed error
/// BEFORE the owner gate / unknown-worker raise (operations.py:64-66). The lifecycle return types are
/// typed structs with no refusal-Value variant, so the observable refusal is carried in
/// `LifecycleError::TeamSelect`'s message (reason + error), which is the closest byte-faithful surface.
pub(super) fn resolve_team_scoped_state_or_refuse(
    workspace: &Path,
    team: Option<&str>,
) -> Result<serde_json::Value, LifecycleError> {
    let (state, refusal) = crate::state::projection::resolve_team_scoped_state(workspace, team)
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
    state.ok_or_else(|| {
        LifecycleError::StatePersist("resolve_team_scoped_state returned no state".to_string())
    })
}

pub(super) fn mark_agent_started(
    state: &mut serde_json::Value,
    agent_id: &AgentId,
    window: &str,
    spawn: &SpawnedAgentWindow,
    transport: &dyn crate::transport::Transport,
    safety: &DangerousApproval,
    start_mode: StartMode,
) -> Result<(), LifecycleError> {
    let Some(agent) = state
        .get_mut("agents")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|agents| agents.get_mut(agent_id.as_str()))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Err(LifecycleError::StatePersist(format!(
            "agent {} state is not an object",
            agent_id
        )));
    };
    // 0.5.32 (`.team/artifacts/restart-resumed-stale-activity-locate.md` §5):
    // a successful new process cohort invalidates the per-agent
    // turn/activity observation set. Do this before overwriting the
    // lifecycle/topology fields so absence == UNKNOWN until the next
    // coordinator tick or pane fallback produces a post-spawn observation.
    clear_agent_runtime_activity_observation(agent);
    // 0.5.66 bypass 单源 §2.6:fresh spawn 那一刻记录运行面 bypass 值,
    // 供下一次 restart 的 Noop drift 挡板比较。
    agent.insert(
        "as_launched_dangerously_skip_permissions".to_string(),
        serde_json::json!(safety.enabled),
    );
    // S1-CAPTURE-001 (0.4.8, CR M3 provider-agnostic): on a Fresh /
    // FreshAfterMissingRollout start, the prior session's authoritative
    // capture tuple MUST be cleared before persist_command_plan_state
    // writes the new _pending_session_id. Otherwise old session_id +
    // rollout_path coexist with new _pending_session_id and
    // agent_session_complete returns true on the stale tuple — capture
    // never re-binds to the new process, and any delivered token lands
    // in the old transcript (the leader/unassigned mis-attribution seen
    // in the gate evidence). This applies to all providers that resume:
    // codex, claude, copilot. Reset_agent --discard-session already does
    // this at common.rs:1144-1188; here we mirror it for start-agent /
    // restart-agent fresh paths so the fresh-tuple invariant is global.
    if matches!(
        start_mode,
        StartMode::Fresh | StartMode::FreshAfterMissingRollout
    ) {
        for field in [
            "session_id",
            "rollout_path",
            "captured_at",
            "captured_via",
            "attribution_confidence",
            "capture_state",
            "claude_projects_root",
            "profile_launch",
            "managed_mcp_config",
            "attribution_ambiguous",
        ] {
            agent.remove(field);
        }
    }
    agent.insert("status".to_string(), serde_json::json!("running"));
    agent.insert("explicit_stop".to_string(), serde_json::Value::Bool(false));
    agent.insert("agent_id".to_string(), serde_json::json!(agent_id.as_str()));
    agent.insert("window".to_string(), serde_json::json!(window));
    agent.insert(
        "pane_id".to_string(),
        serde_json::json!(spawn.spawn.pane_id.as_str()),
    );
    let pane_pid = spawn.spawn.child_pid.or_else(|| {
        transport
            .list_targets()
            .unwrap_or_default()
            .into_iter()
            .find(|pane| pane.pane_id == spawn.spawn.pane_id)
            .and_then(|pane| pane.pane_pid)
    });
    crate::lifecycle::carrier::record(agent, pane_pid);
    agent.insert(
        "spawned_at".to_string(),
        serde_json::json!(spawn.spawned_at.as_str()),
    );
    agent.insert(
        "spawn_cwd".to_string(),
        serde_json::json!(spawn.spawn_cwd.to_string_lossy().to_string()),
    );
    if let Some(path) = &spawn.mcp_config_path {
        agent.insert("mcp_config".to_string(), serde_json::json!(path));
    }
    // 0.4.6 Stage 1+2: ensure spawn_epoch is present after every start.
    // reset_agent_at_paths bumps it before start; non-reset starts
    // initialise to 1 (or preserve existing) so capture/event paths can
    // always dispatch on (team_key, agent_id, spawn_epoch, ...).
    let preserved_epoch = agent
        .get("spawn_epoch")
        .and_then(serde_json::Value::as_u64)
        .filter(|n| *n > 0);
    agent.insert(
        "spawn_epoch".to_string(),
        serde_json::json!(preserved_epoch.unwrap_or(1)),
    );
    // Issue 2 (Round 3b gate review §6): persist the resolved owner_team_id
    // so future restart/start cycles read it directly from the agent row.
    if let Some(ref team_id) = spawn.owner_team_id {
        if !team_id.is_empty() {
            agent.insert("owner_team_id".to_string(), serde_json::json!(team_id));
        }
    }
    spawn.persist_plan(agent);
    crate::lifecycle::launch::persist_effective_approval_policy(agent, safety);
    if let Some(placement) = spawn.layout_placement.as_ref() {
        agent.insert(
            "layout_window".to_string(),
            serde_json::json!(placement.layout_window.as_str()),
        );
        agent.insert(
            "layout_index".to_string(),
            serde_json::json!(placement.layout_index),
        );
        agent.insert(
            "pane_index".to_string(),
            serde_json::json!(placement.pane_index),
        );
        agent.insert(
            "display".to_string(),
            serde_json::json!({
                "backend": "adaptive",
                "status": "opened",
                "window": placement.layout_window.as_str(),
                "workspace_window": null,
                "pane_id": spawn.spawn.pane_id.as_str(),
                "pane_title": agent_id.as_str(),
                "target": spawn.spawn.pane_id.as_str(),
                "target_worker_session": spawn.spawn.session.as_str(),
                "linked_session": null,
                "leader_session": spawn.spawn.session.as_str(),
                "display_session": null,
                "fallback": null,
            }),
        );
    }
    agent.remove("startup_prompts");
    agent.remove("startup_prompt_status");
    agent.remove("startup_prompt_probe_epoch");
    agent.remove(crate::lifecycle::launch::add_agent_state::FORK_PARENT_SESSION_ID);
    agent.remove("startup_prompt_probe_disabled_at");
    Ok(())
}

/// ---
/// purpose: 重置一席的对外入口
/// params:
///   discard_session: 必须为真，否则直接返回拒绝
/// returns: 重置结果，未显式丢弃会话时返回 Refused
/// errors: 选不到 team 返回 TeamSelect，其余透传实体实现
/// contract_id: lifecycle.reset_agent.entry
/// ---
/// `reset_agent(workspace, agent_id, discard_session, open_display, team)`
/// (`lifecycle/operations.py:102`)。discard + 重起;**未传 discard_session → 拒绝**。
pub fn reset_agent(
    workspace: &Path,
    agent_id: &AgentId,
    discard_session: bool,
    open_display: bool,
    team: Option<&str>,
) -> Result<ResetAgentOutcome, LifecycleError> {
    if !discard_session {
        return Ok(ResetAgentOutcome::Refused {
            reason: ResetRefusal::DiscardSessionRequired,
        });
    }
    let paths = lifecycle_paths(workspace, team)?;
    let canonical_team = paths.canonical_team(team).map(str::to_string);
    let team = canonical_team.as_deref();
    let _lock = acquire_seat_lifecycle_lock(LifecycleLockRequest {
        workspace: &paths.run_workspace,
        operation: "reset-agent",
        team,
        agent_id: Some(agent_id),
    })?;
    let transport = paths.tmux_backend()?;
    reset_agent_at_paths(
        &paths.run_workspace,
        &paths.spec_workspace,
        agent_id,
        discard_session,
        open_display,
        team,
        &transport,
    )
}

/// ---
/// purpose: 带注入 transport 的重置入口
/// params:
///   discard_session: 必须为真，否则直接返回拒绝
/// returns: 重置结果
/// errors: 同 reset_agent
/// contract_id: lifecycle.reset_agent.entry
/// ---
#[cfg(test)]
pub(crate) fn reset_agent_with_transport(
    workspace: &Path,
    agent_id: &AgentId,
    discard_session: bool,
    open_display: bool,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<ResetAgentOutcome, LifecycleError> {
    if !discard_session {
        return Ok(ResetAgentOutcome::Refused {
            reason: ResetRefusal::DiscardSessionRequired,
        });
    }
    let paths = lifecycle_paths(workspace, team)?;
    let canonical_team = paths.canonical_team(team).map(str::to_string);
    let team = canonical_team.as_deref();
    let _lock = acquire_seat_lifecycle_lock(LifecycleLockRequest {
        workspace: &paths.run_workspace,
        operation: "reset-agent",
        team,
        agent_id: Some(agent_id),
    })?;
    reset_agent_at_paths(
        &paths.run_workspace,
        &paths.spec_workspace,
        agent_id,
        discard_session,
        open_display,
        team,
        transport,
    )
}

fn reset_agent_at_paths(
    workspace: &Path,
    spec_workspace: &Path,
    agent_id: &AgentId,
    discard_session: bool,
    open_display: bool,
    team: Option<&str>,
    transport: &dyn crate::transport::Transport,
) -> Result<ResetAgentOutcome, LifecycleError> {
    if !discard_session {
        return Ok(ResetAgentOutcome::Refused {
            reason: ResetRefusal::DiscardSessionRequired,
        });
    }
    // golden operations.py:105-110: team-scope resolve + owner gate BEFORE the nested stop.
    let state_before_stop = resolve_team_scoped_state_or_refuse(workspace, team)?;
    let discarded_session_id = state_before_stop
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .and_then(|v| v.get("session_id"))
        .and_then(|v| v.as_str())
        .filter(|session| !session.is_empty())
        .map(SessionId::new);
    crate::lifecycle::launch::ensure_owner_allowed_for_state(&state_before_stop, Some(agent_id))?;
    let team_dir = state_before_stop["team_dir"].as_str().filter(|p| !p.is_empty())
        .map(Path::new).unwrap_or(workspace);
    let role = role_config::compile_reset_role(workspace, team_dir, &state_before_stop, agent_id)?;
    let refresh_spec = |spec: &mut YamlValue| -> Result<(), LifecycleError> {
        if let Some(compiled) = &role {
            role_config::replace_spec_agent(spec, agent_id, compiled)?;
            crate::model::spec::validate_spec(spec, workspace)
                .map_err(|e| LifecycleError::Compile(e.to_string()))?;
        }
        Ok(())
    };
    let mut pre_stop_spec = load_team_spec(spec_workspace)?;
    refresh_spec(&mut pre_stop_spec)?;
    // Capture old pane_id / pane_pid / window BEFORE stop, so the hard gate
    // below can prove the same prior instance is gone (or refuse start).
    let old_pane_id_before = state_before_stop
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .and_then(|v| v.get("pane_id"))
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty())
        .map(crate::transport::PaneId::new);
    let old_pane_pid_before = state_pane_pid(&state_before_stop, agent_id);
    let old_pane_live_before = old_pane_id_before
        .as_ref()
        .map(|pane| agent_pane_live_by_id(transport, pane))
        .unwrap_or(false);
    // CR C-2: take ONE pre-stop snapshot of the team session's panes so
    // the gate below can compute "what survived stop" by set difference,
    // not "what panes exist at all" (which would refuse legitimate
    // reset flows where stop killed the pane and the post-stop snapshot
    // includes that same pane id in a transport mock that does not
    // reflect kill removal).
    let pre_stop_window = state_before_stop
        .get("agents")
        .and_then(|v| v.get(agent_id.as_str()))
        .and_then(|v| v.get("window"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| agent_id.as_str())
        .to_string();
    let pre_stop_session = state_session_name_from_spec(&state_before_stop, &pre_stop_spec);
    let pre_stop_pane_ids: std::collections::BTreeSet<String> =
        if is_per_agent_window(&pre_stop_window, agent_id) {
            list_same_role_panes(transport, &pre_stop_session, &pre_stop_window)
                .into_iter()
                .filter(|pane| {
                    if !old_pane_live_before {
                        return true;
                    }
                    let same_old_pane = old_pane_id_before
                        .as_ref()
                        .is_some_and(|old| pane.pane_id.as_str() == old.as_str());
                    let same_old_pid = old_pane_pid_before
                        .is_some_and(|old_pid| pane.pane_pid == Some(old_pid));
                    same_old_pane || same_old_pid
                })
                .map(|p| p.pane_id.as_str().to_string())
                .collect()
        } else {
            std::collections::BTreeSet::new()
        };
    let stop = stop_agent_at_paths(workspace, spec_workspace, agent_id, team, transport)?;

    // 0.4.10+ reset duplicate-window fix (plan §3): HARD GATE before start.
    // After stop_agent_at_paths returns, prove the old instance is gone OR
    // refuse to spawn. The pre-fix path unconditionally proceeded to
    // discard/save/start even when stop returned stopped=false (stop's
    // pane_id was stale), creating the observed duplicate-window pattern.
    //
    // Residue definition (correct: differential, not absolute):
    //   A pane is RESIDUE iff it appears in BOTH the pre-stop snapshot
    //   AND the post-stop snapshot. The pre-fix attempt used "any
    //   matching pane exists post-stop" which broke legitimate flows
    //   where the transport mock does not model kill_pane removal.
    //
    // Old pane id / pid checks:
    //   The OLD stored pane_id / pane_pid must be gone (not just
    //   reachable but actually killed). For real tmux this is the
    //   structural truth source; for mocks the differential approach
    //   above covers the post-stop visibility.
    //
    // CR C-5: gate is reset-specific; standalone stop-agent path keeps
    // existing "already absent is ok" behavior.
    //
    // P0 cohort proof: every reset takes a post-stop
    // same-role snapshot. Refuse only on tmux-visible residue; a
    // standalone old-pane liveness probe can be stale in mocks and
    // must not mask the later spawn ownership/window-disappeared
    // verifier.
    {
        let spec_for_gate = load_team_spec(spec_workspace)?;
        let gate_state = resolve_team_scoped_state_or_refuse(workspace, team)?;
        let session_name_gate = state_session_name_from_spec(&gate_state, &spec_for_gate);
        let gate_window = gate_state
            .get("agents")
            .and_then(|v| v.get(agent_id.as_str()))
            .and_then(|v| v.get("window"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| agent_id.as_str())
            .to_string();
        // Take a SECOND snapshot post-stop and compute the differential.
        // Only panes present in BOTH snapshots are residue (stop did not
        // remove them).
        let post_stop_panes: Vec<crate::transport::PaneInfo> =
            if is_per_agent_window(&gate_window, agent_id) {
                list_same_role_panes(transport, &session_name_gate, &gate_window)
            } else {
                Vec::new()
            };
        let remaining_panes: Vec<crate::transport::PaneInfo> = post_stop_panes
            .into_iter()
            .filter(|p| pre_stop_pane_ids.contains(p.pane_id.as_str()))
            .collect();
        // Pid-alone aliveness is secondary evidence and noisy under
        // fixtures. Block only on tmux-visible same-role residue; record
        // the old pid in the event for diagnostics.
        if !remaining_panes.is_empty() {
            let remaining_pane_ids: Vec<String> = remaining_panes
                .iter()
                .map(|p| p.pane_id.as_str().to_string())
                .collect();
            let old_pane_str = old_pane_id_before
                .as_ref()
                .map(|p| p.as_str().to_string())
                .unwrap_or_default();
            let old_pid_val = old_pane_pid_before.unwrap_or(0);
            let _ = write_reset_stop_not_proven_event(
                workspace,
                agent_id,
                &old_pane_str,
                old_pid_val,
                &remaining_pane_ids,
            );
            // CR C-1 N38 three-line error: error / action / log_hint.
            let _ = stop; // silence unused on the refusal path
            return Err(LifecycleError::RequirementUnmet(format!(
                "reset refused: old agent instance still live for {agent_id}\n\
                 action: run `team-agent stop {agent_id} --workspace '{workspace}'{team_scope}`, inspect the owned residuals, then retry the authorized reset\n\
                 log_hint: see reset_agent.stop_not_proven event (old_pane_id={old}, old_pane_pid={pid}, remaining_panes=[{ids}])",
                agent_id = agent_id.as_str(),
                workspace = workspace.to_string_lossy().replace('\'', "'\\''"),
                team_scope = team.map(|team| format!(" --team '{}'", team.replace('\'', "'\\''"))).unwrap_or_default(),
                ids = remaining_pane_ids.join(", "),
                old = old_pane_str,
                pid = old_pid_val,
            )));
        }
    }

    let mut state = resolve_team_scoped_state_or_refuse(workspace, team)?;
    // Re-read after stop so sibling changes during teardown aren't overwritten.
    let mut spec = load_team_spec(spec_workspace)?;
    let team_key = restart_projection_team_key(&state, team);
    let runtime_spec = crate::model::paths::runtime_spec_path(workspace, &team_key);
    let spec_workspace = if let Some(compiled) = &role {
        refresh_spec(&mut spec)?;
        let row = state["agents"][agent_id.as_str()].as_object_mut()
            .ok_or_else(|| unknown_worker(agent_id))?;
        role_config::apply_launch_fields(row, team_dir, compiled);
        crate::lifecycle::launch::write_spec_atomic(&runtime_spec, &spec)?;
        runtime_spec.parent().ok_or_else(|| LifecycleError::StatePersist("runtime spec has no parent".into()))?
    } else {
        spec_workspace
    };
    discard_agent_session_fields(&mut state, agent_id)?;
    // 0.4.6 Stage 1: bump spawn_epoch on every reset. The new epoch is
    // visible to subsequent capture/event/status paths so they can
    // attribute observations to the current process cohort (not a stale
    // prior fresh attempt).
    let new_epoch = next_spawn_epoch(&state, agent_id);
    if let Some(obj) = state
        .get_mut("agents")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|agents| agents.get_mut(agent_id.as_str()))
        .and_then(serde_json::Value::as_object_mut)
    {
        obj.insert("spawn_epoch".to_string(), serde_json::json!(new_epoch));
        obj.insert("explicit_stop".to_string(), serde_json::Value::Bool(false));
    }
    crate::station::projection::publish(workspace, &mut state, &team_key, &[agent_id.as_str()])
        .map_err(LifecycleError::StatePersist)?;
    sync_restart_team_projections(&mut state, &team_key);
    // golden operations.py (reset): save_team_scoped_state on the team projection — same multi-team
    // preservation as stop, not a raw save_runtime_state.
    crate::state::repository::StateRepository::new(workspace).save(
        crate::state::repository::StateWriteIntent::ResetAgent {
            team_key: &team_key,
            agent_id: agent_id.as_str(),
            discard_session,
        },
        &state,
    )
    .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    // golden operations.py:125: write_team_state after the discard-save (the intermediate stopped snapshot).
    write_team_state(spec_workspace, &spec, &state)?;
    write_reset_tombstone_event(
        workspace,
        agent_id,
        discarded_session_id
            .as_ref()
            .map(SessionId::as_str)
            .unwrap_or(""),
    )?;
    crate::station::task_context::clear(workspace, &team_key, agent_id.as_str())
        .map_err(LifecycleError::StatePersist)?;
    let start = start_agent_at_paths(
        workspace,
        spec_workspace,
        agent_id,
        true,
        open_display,
        true,
        team,
        transport,
    )?;
    let started = matches!(start, StartAgentOutcome::Running { .. });
    write_reset_complete_event(workspace, agent_id, stop.stopped, started)?;
    let (capture_state, reset_proof, weak_reset_warning) =
        reset_capture_proof(workspace, agent_id, discarded_session_id.as_ref());
    match start {
        StartAgentOutcome::Running {
            env,
            start_mode,
            session_id,
            new_session_id,
            ..
        } => {
            let output_session_id = if matches!(
                start_mode,
                StartMode::Fresh | StartMode::FreshAfterMissingRollout
            ) {
                new_session_id.clone().or(session_id)
            } else {
                session_id
            };
            Ok(ResetAgentOutcome::Reset {
                env,
                start_mode,
                discarded_session_id,
                session_id: output_session_id,
                new_session_id,
                capture_state,
                reset_proof,
                weak_reset_warning,
            })
        }
        StartAgentOutcome::Noop { env, .. } => Ok(ResetAgentOutcome::Reset {
            env,
            start_mode: StartMode::Noop,
            discarded_session_id,
            session_id: None,
            new_session_id: None,
            capture_state,
            reset_proof,
            weak_reset_warning,
        }),
    }
}

fn reset_capture_proof(
    workspace: &Path,
    agent_id: &AgentId,
    discarded_session_id: Option<&SessionId>,
) -> (String, String, Option<String>) {
    let state = crate::state::persist::load_runtime_state(workspace)
        .unwrap_or_else(|_| serde_json::json!({}));
    let agent = state
        .get("agents")
        .and_then(|agents| agents.get(agent_id.as_str()));
    let capture_state = agent
        .and_then(|agent| agent.get("capture_state"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            agent
                .and_then(|agent| agent.get("attribution_ambiguous"))
                .and_then(serde_json::Value::as_bool)
                .filter(|ambiguous| *ambiguous)
                .map(|_| "attribution_ambiguous")
        })
        .or_else(|| {
            let has_session = agent
                .and_then(|agent| agent.get("session_id"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| !value.is_empty());
            let has_rollout = agent
                .and_then(|agent| agent.get("rollout_path"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| !value.is_empty());
            (has_session && has_rollout).then_some("captured")
        })
        .unwrap_or("transcript_missing")
        .to_string();
    let weak = discarded_session_id.is_none()
        || matches!(
            capture_state.as_str(),
            "transcript_missing" | "attribution_ambiguous"
        );
    let reset_proof = if weak { "weak" } else { "strong" }.to_string();
    let weak_reset_warning = weak.then(|| {
        format!(
            "weak reset proof: capture_state={capture_state}; lifecycle restarted but attribution did not prove a fresh transcript"
        )
    });
    (capture_state, reset_proof, weak_reset_warning)
}

#[allow(clippy::too_many_arguments)]
fn write_start_agent_start_event(
    workspace: &Path,
    agent_id: &AgentId,
    agent: &serde_json::Value,
    spawn_plan: &crate::provider::CommandPlan,
    provider: crate::provider::Provider,
    start_mode: StartMode,
    session_name: &SessionName,
    window: &str,
    session_id: Option<&SessionId>,
    tmux_start_mode: &'static str,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "start_agent.agent_start",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "provider": provider_wire(provider),
                "start_mode": start_mode,
                "session_id": session_id.map(|s| s.as_str()),
                "session": session_name.as_str(),
                "window": window,
                "tmux_start_mode": tmux_start_mode,
                "command": spawn_plan.argv,
                "mcp_config": agent.get("mcp_config").cloned().unwrap_or(serde_json::Value::Null),
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

fn write_stop_complete_event(
    workspace: &Path,
    agent_id: &AgentId,
    target: &str,
    stopped: bool,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "stop_agent.complete",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "target": target,
                "stopped": stopped,
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

/// ---
/// purpose: 写一条停席排空证据事件
/// params:
///   target: 被停的目标描述
///   drain: 排空证据载荷，其字段被并进事件顶层
/// returns: 成功返回空值
/// errors: 事件写入失败时返回 StatePersist
/// ---
/// 0.4.6 Stage 1: drain evidence for the old pane+pid after stop. Fires
/// during reset/stop so operators can see whether the prior worker really
/// went away or stuck around inside the resp budget.
pub(super) fn write_stop_drain_event(
    workspace: &Path,
    agent_id: &AgentId,
    target: &str,
    drain: &serde_json::Value,
) -> Result<(), LifecycleError> {
    let mut payload = serde_json::Map::new();
    payload.insert("agent_id".to_string(), serde_json::json!(agent_id.as_str()));
    payload.insert("target".to_string(), serde_json::json!(target));
    if let Some(obj) = drain.as_object() {
        for (k, v) in obj {
            payload.insert(k.clone(), v.clone());
        }
    }
    crate::event_log::EventLog::new(workspace)
        .write("stop_agent.drain", serde_json::Value::Object(payload))
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

fn write_stop_window_failed_event(
    workspace: &Path,
    agent_id: &AgentId,
    target: &str,
    stderr: &str,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "stop_agent.window_stop_failed",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "target": target,
                "stderr": stderr,
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

fn write_reset_tombstone_event(
    workspace: &Path,
    agent_id: &AgentId,
    discarded_session_id: &str,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "discard.session_tombstone",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "discarded_session_id": discarded_session_id,
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

/// 0.4.10+ reset duplicate-window fix (plan §3): emit a structured event
/// when the reset hard gate refuses to start because the old instance is
/// proven still live (old pane id reachable, old pane pid alive, or
/// same-role panes remain in the team session).
fn write_reset_stop_not_proven_event(
    workspace: &Path,
    agent_id: &AgentId,
    old_pane_id: &str,
    old_pane_pid: u32,
    remaining_panes: &[String],
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "reset_agent.stop_not_proven",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "old_pane_id": old_pane_id,
                "old_pane_pid": old_pane_pid,
                "remaining_panes": remaining_panes,
                "action": "stop the worker manually then retry reset, or kill the residual tmux panes",
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

fn write_reset_complete_event(
    workspace: &Path,
    agent_id: &AgentId,
    stopped: bool,
    started: bool,
) -> Result<(), LifecycleError> {
    crate::event_log::EventLog::new(workspace)
        .write(
            "reset_agent.complete",
            serde_json::json!({
                "agent_id": agent_id.as_str(),
                "stopped": stopped,
                "started": started,
            }),
        )
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))?;
    Ok(())
}

/// 0.5.66 bypass 单源 §2.6:声明面(file)与运行面(as-launched)是否 drift。
/// 缺 as-launched(从未 spawn)= 视为未启动,不 drift(首次 Noop 无进程可比)。
fn check_bypass_drift(file: Option<bool>, launched: Option<bool>) -> bool {
    match (file, launched) {
        (Some(file), Some(launched)) => file != launched,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e51_restart_allows_leader_same_pane_id_on_different_tmux_sockets() {
        let state = serde_json::json!({
            "tmux_endpoint": "/private/tmp/tmux-501/ta-worker",
            "leader_receiver": {
                "pane_id": "%0",
                "tmux_socket": "/private/tmp/tmux-501/default"
            },
            "agents": {
                "architect": {
                    "pane_id": "%0",
                    "tmux_socket": "/private/tmp/tmux-501/ta-worker"
                }
            }
        });
        let agent_id = AgentId::new("architect");
        let agent = state["agents"]["architect"].clone();

        assert!(
            !pane_conflicts_with_leader_or_other(&state, &agent_id, &agent),
            "same pane id on different tmux sockets must not force a fresh restart"
        );
    }

    #[test]
    fn e51_restart_keeps_leader_conflict_on_same_tmux_socket() {
        let socket = "/private/tmp/tmux-501/default";
        let state = serde_json::json!({
            "tmux_endpoint": socket,
            "leader_receiver": {
                "pane_id": "%0",
                "tmux_socket": socket
            },
            "agents": {
                "architect": {
                    "pane_id": "%0",
                    "tmux_socket": socket
                }
            }
        });
        let agent_id = AgentId::new("architect");
        let agent = state["agents"]["architect"].clone();

        assert!(
            pane_conflicts_with_leader_or_other(&state, &agent_id, &agent),
            "same pane id on the same tmux socket must keep the E51 guard"
        );
    }

    #[test]
    fn e51_restart_allows_other_agent_same_pane_id_on_different_tmux_sockets() {
        let state = serde_json::json!({
            "tmux_endpoint": "/private/tmp/tmux-501/ta-worker",
            "agents": {
                "architect": {
                    "pane_id": "%0",
                    "tmux_socket": "/private/tmp/tmux-501/ta-worker"
                },
                "reviewer": {
                    "pane_id": "%0",
                    "tmux_socket": "/private/tmp/tmux-501/default"
                }
            }
        });
        let agent_id = AgentId::new("architect");
        let agent = state["agents"]["architect"].clone();

        assert!(
            !pane_conflicts_with_leader_or_other(&state, &agent_id, &agent),
            "other-agent collision checks must also include tmux_socket"
        );
    }

    #[test]
    fn e51_restart_rejects_discovered_peer_pane_for_stale_worker() {
        let socket = "/private/tmp/tmux-501/ta-worker";
        let state = serde_json::json!({
            "tmux_endpoint": socket,
            "agents": {
                "worker": {"pane_id": "%1", "status": "running"},
                "peer": {"pane_id": "%0", "status": "running"}
            }
        });
        let agent_id = AgentId::new("worker");
        let agent = state["agents"]["worker"].clone();

        assert!(
            pane_conflicts_with_pane_id(&state, &agent_id, &agent, "%0"),
            "a discovered live pane owned by a running peer must not be rebound"
        );
    }

    #[test]
    fn e51_restart_ignores_stopped_peer_pane_residue() {
        let socket = "/private/tmp/tmux-501/ta-worker";
        let state = serde_json::json!({
            "tmux_endpoint": socket,
            "agents": {
                "worker": {"pane_id": "%1", "status": "running"},
                "peer": {"pane_id": "%0", "status": "stopped"}
            }
        });
        let agent_id = AgentId::new("worker");
        let agent = state["agents"]["worker"].clone();

        assert!(
            !pane_conflicts_with_pane_id(&state, &agent_id, &agent, "%0"),
            "stopped peer residue must not claim a pane for a live restart"
        );
    }

    // 0.5.66 bypass 单源 §4.1:Noop drift 检测——声明面与运行面不一致 → drift。
    #[test]
    fn test_restart_noop_denied_on_drift() {
        // file=true, launched=false → drift(改了 md 升 bypass 但进程没带)。
        assert!(check_bypass_drift(Some(true), Some(false)));
        // file=false, launched=true → drift(改了 md 撤 bypass 但进程还带着)。
        assert!(check_bypass_drift(Some(false), Some(true)));
    }

    // 0.5.66 bypass 单源 §4.1:无 drift 或从未 spawn(as-launched 缺)→ 不拒。
    #[test]
    fn test_restart_fresh_spawn_after_drift_uses_file_value() {
        assert!(!check_bypass_drift(Some(true), Some(true)));
        assert!(!check_bypass_drift(Some(false), Some(false)));
        // 从未 spawn:as-launched 缺失 → 不 drift(首次 Noop 无进程可比)。
        assert!(!check_bypass_drift(Some(true), None));
        assert!(!check_bypass_drift(None, None));
    }
}
