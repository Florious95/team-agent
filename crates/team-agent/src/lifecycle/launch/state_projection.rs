//! ---
//! purpose: 冷启后把席位实况投影进 runtime state，并做团队级合并、投影与 owner 清洗
//! contract:
//!   provides:
//!     - name: persist_spawn_agent_state
//!       what: 按 spawn 结果与 tmux 实况写出各席位状态，分 running/spawn_failed
//!     - name: save_launched_team_state_for_key
//!       what: 把本次团队状态并入既有 state，投影后经 repository 落盘
//!     - name: merge_workspace_team_state_with_key
//!       what: 以显式团队键把本次状态并进 teams 表，不丢既有团队
//!     - name: drop_worker_pane_seeded_owner
//!       what: 识别出被 worker pane 误种的 owner 并改种 unbound owner
//!   depends:
//!     - crate::state::repository
//!     - crate::state::projection
//!     - crate::state::persist
//!     - crate::state::ownership
//!     - crate::tmux_backend
//!     - crate::lifecycle::launch::agent_state
//!     - crate::lifecycle::launch::identity
//!     - crate::lifecycle::launch::leader_context
//!     - crate::lifecycle::launch::spec_state
//!     - crate::lifecycle::launch::worker_env
//! boundary:
//!   - 只写 state，不 spawn、不 kill、不开显示
//!   - 落盘一律经 StateRepository 带写意图，不直接改文件
//!   - owner 归属判不准时倒向 unbound，不认领他队的 pane
//! maturity: wired
//! ---
//!
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};
use crate::lifecycle::profile_launch::parse_provider;
use crate::lifecycle::*;
use crate::model::enums::{AuthMode, PaneLiveness, Provider, ProviderEffort};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value};
use crate::state::persist::load_runtime_state;
use crate::transport::{PaneId, SessionName, Target, Transport};

use super::agent_state::running_agent_state;
use super::identity::{explicit_active_team_key, runtime_team_key_for_spec};
use super::leader_context::{
    owner_pane_belongs_to_other_team, seed_unbound_launched_owner, unbound_launched_owner,
};
use super::spec_state::spec_agent_values;
use super::worker_env::spawn_timestamp_for_agent;

/// ---
/// purpose: 把本次 spawn 的结果写成 runtime state 里的各席位状态
/// params:
///   started: 本次 spawn 成功返回的席位
///   transport: 用于查活窗口与 pane pid
/// returns: 返回本次会话的所有权标记。spawn 后窗口不在的记 spawn_failed，其余记 running
/// errors: 读或写 runtime state 失败时返回 StatePersist
/// ---
pub(super) fn persist_spawn_agent_state(
    workspace: &Path,
    spec_path: &Path,
    spec: &Value,
    session_name: &SessionName,
    transport: &dyn Transport,
    started: &[StartedAgent],
    _waiting: &[super::spawn::StagedWorker],
) -> Result<String, LifecycleError> {
    let team_id = runtime_team_key_for_spec(spec_path, spec, session_name);
    let mut state = crate::state::persist::with_runtime_state_lock_without_migrations(workspace, |raw| {
        let state = raw.unwrap_or_else(|| serde_json::json!({"agents": {}}));
        if state["teams"].as_object().is_some_and(|teams| !teams.is_empty()) {
            if !state["teams"][&team_id].is_object() {
                return Err(LifecycleError::StatePersist(format!("missing team projection for {team_id}")));
            }
            let mut selected = crate::state::projection::project_top_level_view(&state, &team_id);
            if selected["session_name"].as_str().is_some_and(|name| !name.is_empty() && name != session_name.as_str()) {
                return Err(LifecycleError::StatePersist(format!("spawn session differs from team {team_id}")));
            }
            selected["session_name"] = serde_json::json!(session_name.as_str());
            return Ok(selected);
        }
        // A legacy single-team state may predate canonical keys; an explicit
        // different key is not a legacy fallback.
        if state["team_key"].as_str().is_some_and(|key| !key.is_empty() && key != team_id) {
            return Err(LifecycleError::StatePersist(format!("launch projection belongs to another team, not {team_id}")));
        }
        Ok(state)
    }).map_err(|error| LifecycleError::StatePersist(format!("{}: {error}", crate::state::persist::runtime_state_path(workspace).display())))??;
    let worker_tmux_socket = launched_worker_tmux_socket(transport, workspace);
    drop_worker_pane_seeded_owner(&mut state, &team_id, started, worker_tmux_socket.as_deref());
    super::annotate_runtime_tmux_endpoint(&mut state, transport, workspace);
    let pane_pids_by_agent = pane_pids_by_started_agent(transport, started);
    // E5 解耦:profiles 随**角色定义**(team_dir),不随 spec(已迁出到 .team/runtime)。
    // 优先 state.team_dir(角色目录),回落 spec_path.parent()(legacy 同目录布局)。
    let profile_dir = state
        .get("team_dir")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|dir| Path::new(dir).join("profiles"))
        .unwrap_or_else(|| spec_path.parent().unwrap_or(workspace).join("profiles"));
    let mut agents = serde_json::Map::new();
    let mut spawn_index = 0_u32;
    for agent in spec_agent_values(spec) {
        let Some(id) = agent.get("id").and_then(Value::as_str) else {
            continue;
        };
        #[cfg(unix)]
        if agent
            .get("provider")
            .and_then(Value::as_str)
            .and_then(crate::contract_runtime::registry::descriptor)
            .is_some()
        {
            let projected = crate::contract_runtime::framework::project_seat(workspace, &team_id, id)
                .map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
            agents.insert(id.to_string(), projected);
            continue;
        }
        let provider = agent
            .get("provider")
            .and_then(Value::as_str)
            .and_then(parse_provider)
            .unwrap_or(Provider::Codex);
        let started_agent = started.iter().find(|agent| agent.agent_id.as_str() == id);
        let window = agent.get("window").and_then(Value::as_str).unwrap_or(id);
        if started_agent.is_none() {
            agents.insert(
                id.to_string(),
                failed_agent(id, window, serde_json::json!(provider)),
            );
            continue;
        }
        let pane_pid = pane_pids_by_agent.get(id).copied();
        let spawned_at = started_agent
            .map(|started| started.spawned_at.clone())
            .unwrap_or_else(|| spawn_timestamp_for_agent(spawn_index));
        spawn_index = spawn_index.saturating_add(1);
        agents.insert(
            id.to_string(),
            running_agent_state(
                agent,
                id,
                provider,
                workspace,
                workspace,
                &spawned_at,
                &team_id,
                Some(agent_id_to_pane_id(started, id)),
                pane_pid,
                started_agent,
                Some(&profile_dir),
            )?,
        );
        #[cfg(unix)]
        if let Some(rpc) = _waiting
            .get((spawn_index - 1) as usize)
            .and_then(|worker| worker.rpc.as_ref())
        {
            agents[id]["pi_rpc"] = serde_json::json!(rpc.marker);
            agents[id]["owner_team_id"] = serde_json::json!(team_id);
        }
    }
    // A native member already bound this session, even if a legacy worker
    // appeared later in the same launch. Keep that marker for the whole roster.
    let generation = state["generation"].as_str()
        .filter(|_| agents.values().any(|agent| agent["runtime_family"] == "contract"))
        .or_else(|| started.first().map(|agent| agent.spawned_at.as_str()))
        .unwrap_or(session_name.as_str()).to_owned();
    // Use the same birth identity as the native session owner marker. Worker
    // spawned_at may change on start-agent; this session generation must not.
    if let Some(obj) = state.as_object_mut() {
        obj.insert(
            "session_name".into(),
            serde_json::json!(session_name.as_str()),
        );
        obj.insert("agents".to_string(), serde_json::Value::Object(agents));
        obj.insert("generation".to_string(), serde_json::json!(generation));
    } else {
        state = serde_json::json!({"agents": agents, "generation": generation});
    }
    save_launched_team_state_for_key(workspace, &state, Some(&team_id), None)?;
    Ok(generation)
}

fn failed_agent(id: &str, window: &str, provider: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "status": "spawn_failed",
        "provider": provider,
        "agent_id": id,
        "window": window,
        "reason": "tmux window not present after spawn",
    })
}

/// Correct only vanished windows; do not reconstruct live rows after providers
/// have started publishing session and activity data.
pub(super) fn reconcile_windows(
    workspace: &Path,
    team: &str,
    started: &mut Vec<StartedAgent>,
    windows: &[crate::transport::WindowName],
) -> Result<(), LifecycleError> {
    let present = |agent: &StartedAgent| {
        windows
            .iter()
            .any(|w| w.as_str() == agent.agent_id.as_str())
    };
    if started.iter().all(present) {
        return Ok(());
    }
    let mut state = crate::state::projection::select_runtime_state(workspace, Some(team))
        .map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
    for agent in started.iter().filter(|agent| !present(agent)) {
        let id = agent.agent_id.as_str();
        let row = &state["agents"][id];
        if row["pane_id"] == agent.target && row["spawned_at"] == agent.spawned_at {
            let mut failed = failed_agent(id, id, row["provider"].clone());
            failed["station_instance_id"] = row["station_instance_id"].clone();
            state["agents"][id] = failed;
            crate::station::projection::publish(workspace, &mut state, team, &[id])
                .map_err(LifecycleError::StatePersist)?;
            crate::state::repository::StateRepository::new(workspace)
                .commit(
                    crate::state::repository::StateWriteIntent::StartAgent {
                        team_key: team,
                        agent_id: id,
                    },
                    |latest| {
                        let row = &latest["agents"][id];
                        if row["pane_id"] == agent.target && row["spawned_at"] == agent.spawned_at {
                            latest["agents"][id] = state["agents"][id].take();
                        }
                    },
                )
                .map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
        }
    }
    started.retain(present);
    Ok(())
}

/// ---
/// purpose: 给出各已起席位对应 pane 的进程号
/// returns: agent_id 到 pane pid 的映射，查不到的席位不出现
/// ---
pub(super) fn pane_pids_by_started_agent(
    transport: &dyn Transport,
    started: &[StartedAgent],
) -> BTreeMap<String, u32> {
    let panes = transport.list_targets().unwrap_or_default();
    started
        .iter()
        .filter_map(|agent| {
            panes
                .iter()
                .find(|pane| pane.pane_id.as_str() == agent.target)
                .and_then(|pane| pane.pane_pid)
                .map(|pid| (agent.agent_id.as_str().to_string(), pid))
        })
        .collect()
}

/// ---
/// purpose: 由 agent id 找出它这次 spawn 的目标 pane
/// returns: 命中的 pane 串，找不到时为空串
/// ---
pub(super) fn agent_id_to_pane_id<'a>(started: &'a [StartedAgent], agent_id: &str) -> &'a str {
    started
        .iter()
        .find(|agent| agent.agent_id.as_str() == agent_id)
        .map(|agent| agent.target.as_str())
        .unwrap_or("")
}


/// ---
/// purpose: 保存本次团队状态的实体实现，含团队键钉死、owner 清洗、合并与投影
/// params:
///   team_key: 显式团队键，为空则由 state 推算
///   added_agent_id: 本次新增席位 id，写进写意图
/// returns: 成功返回空值
/// errors: 落盘失败时返回 StatePersist
/// contract_id: lifecycle.state_projection.save_launched_team_state
/// ---
pub(super) fn save_launched_team_state_for_key(
    workspace: &Path,
    launched: &serde_json::Value,
    team_key: Option<&str>,
    added_agent_id: Option<&str>,
) -> Result<(), LifecycleError> {
    let existing = load_runtime_state(workspace).unwrap_or_else(|_| serde_json::json!({}));
    let launched_key = team_key
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::state::projection::team_state_key(launched));
    let mut launched = launched.clone();
    if let Some(obj) = launched.as_object_mut() {
        // RM-039-STAT-001 second-round fix (architect verdict
        // 2026-06-22): the canonical runtime team key MUST be written
        // explicitly to `state.team_key`, not only inferred from
        // `team_dir` by `team_state_key`'s cascade. The historical
        // bug: when `team_dir = "./.team/current"` and the runtime team
        // is `rm039-status-working-891`, `team_state_key` cascades to
        // the team_dir basename (`current`), but `active_team_key` is
        // the real team key. Coordinator tick uses `team_state_key`
        // when saving the team-scoped state, so writes land on
        // `teams.current` instead of `teams.<active_team_key>`. Status
        // reads `teams[active_team_key]`, sees stale data.
        //
        // Writing `team_key=launched_key` here pins the first branch of
        // `team_state_key` so the cascade returns the canonical runtime
        // team key everywhere — coordinator tick, save_team_scoped_state,
        // and status selector all agree.
        obj.insert(
            "team_key".to_string(),
            serde_json::Value::String(launched_key.clone()),
        );
        obj.insert(
            "active_team_key".to_string(),
            serde_json::Value::String(launched_key.clone()),
        );
        obj.entry("is_external_leader".to_string())
            .or_insert(serde_json::Value::Bool(false));
    }
    promote_launched_binding_from_team_entry(&mut launched, &launched_key);
    preserve_existing_leader_topology(&existing, &launched_key, &mut launched);
    drop_foreign_seeded_owner(&existing, &launched_key, &mut launched);
    drop_bare_worker_seeded_owner(&mut launched, &launched_key);
    let published_ids: Vec<String> = match added_agent_id {
        Some(id) => vec![id.to_string()],
        None => launched.get("agents").and_then(serde_json::Value::as_object)
            .map(|agents| agents.keys().cloned().collect()).unwrap_or_default(),
    };
    let published_refs: Vec<&str> = published_ids.iter().map(String::as_str).collect();
    crate::station::projection::publish(workspace, &mut launched, &launched_key, &published_refs)
        .map_err(LifecycleError::StatePersist)?;
    let merged = if team_key.is_some() {
        merge_workspace_team_state_with_key(&existing, &launched, &launched_key)
    } else {
        crate::state::projection::merge_workspace_team_state(&existing, &launched)
    };
    let mut projected = crate::state::projection::project_top_level_view(&merged, &launched_key);
    drop_unbound_top_level_owner(&mut projected);
    let intent = crate::state::repository::StateWriteIntent::launch_team_or_add_agent(
        &launched_key,
        added_agent_id,
    );
    crate::state::repository::StateRepository::new(workspace)
        .save(intent, &projected)
        .map_err(|e| LifecycleError::StatePersist(e.to_string()))
}

/// ---
/// purpose: 本次状态没写 leader 拓扑字段时，从既有状态里补回来
/// params:
///   launched: 就地补 is_external_leader 与 leader_client，已有同名键不覆盖
/// ---
pub(super) fn preserve_existing_leader_topology(
    existing: &serde_json::Value,
    launched_key: &str,
    launched: &mut serde_json::Value,
) {
    let Some(obj) = launched.as_object_mut() else {
        return;
    };
    let existing_team = match existing["teams"].as_object().filter(|teams| !teams.is_empty()) {
        Some(teams) => teams.get(launched_key),
        None if crate::state::projection::team_state_key(existing) == launched_key => Some(existing),
        None => None,
    };
    for key in ["is_external_leader", "leader_client"] {
        if !obj.contains_key(key) {
            if let Some(value) = existing_team.and_then(|team| team.get(key)) {
                obj.insert(key.to_string(), value.clone());
            }
        }
    }
}

/// ---
/// purpose: 无 leader 身份环境且 owner pane 形如首席 pane 时改种 unbound owner
/// params:
///   launched: 就地改写
/// ---
pub(super) fn drop_bare_worker_seeded_owner(launched: &mut serde_json::Value, launched_key: &str) {

    let pane = launched
        .get("team_owner")
        .and_then(|owner| owner.get("pane_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if pane.ends_with("-first") {
        seed_unbound_launched_owner(launched, launched_key);
    }
}

/// ---
/// purpose: 以显式团队键把本次状态并进 teams 表
/// returns: 合并后的 state；既有顶层 session 名为空或团队键相同时保留既有 teams 并覆盖本键，否则以既有状态为底再补进本次团队
/// ---
pub(super) fn merge_workspace_team_state_with_key(
    existing: &serde_json::Value,
    launched: &serde_json::Value,
    launched_key: &str,
) -> serde_json::Value {
    let mut launched_obj = launched.as_object().cloned().unwrap_or_default();
    let mut teams = existing
        .get("teams")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    let launched_entry = crate::state::projection::compact_team_state(launched);
    if existing
        .get("session_name")
        .and_then(serde_json::Value::as_str)
        .is_none_or(|session| session.is_empty())
    {
        teams.insert(launched_key.to_string(), launched_entry);
        launched_obj.insert("teams".to_string(), serde_json::Value::Object(teams));
        return serde_json::Value::Object(launched_obj);
    }

    let existing_key = explicit_active_team_key(existing)
        .unwrap_or_else(|| crate::state::projection::team_state_key(existing));
    if existing_key == launched_key {
        let mut teams = existing
            .get("teams")
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        teams.insert(launched_key.to_string(), launched_entry);
        launched_obj.insert("teams".to_string(), serde_json::Value::Object(teams));
        return serde_json::Value::Object(launched_obj);
    }

    let mut merged = existing.as_object().cloned().unwrap_or_default();
    let mut teams = merged
        .get("teams")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    teams
        .entry(existing_key)
        .or_insert_with(|| crate::state::projection::compact_team_state(existing));
    teams.insert(launched_key.to_string(), launched_entry);
    merged.insert("teams".to_string(), serde_json::Value::Object(teams));
    serde_json::Value::Object(merged)
}

/// ---
/// purpose: 把 teams 表里本团队的绑定字段提到顶层
/// params:
///   launched: 就地补 leader_receiver、team_owner 与 owner_epoch，已有同名键不覆盖
/// ---
pub(super) fn promote_launched_binding_from_team_entry(
    launched: &mut serde_json::Value,
    launched_key: &str,
) {
    let entry = launched
        .get("teams")
        .and_then(|teams| teams.get(launched_key))
        .cloned();
    let Some(entry) = entry else {
        return;
    };
    let Some(obj) = launched.as_object_mut() else {
        return;
    };
    for key in ["leader_receiver", "team_owner", "owner_epoch"] {
        if !obj.contains_key(key) {
            if let Some(value) = entry.get(key) {
                obj.insert(key.to_string(), value.clone());
            }
        }
    }
}

/// ---
/// purpose: 顶层 owner 的 pane 不像真实 pane 时把顶层绑定字段整组删掉
/// params:
///   state: 就地删 leader_receiver、team_owner 与 owner_epoch
/// ---
pub(super) fn drop_unbound_top_level_owner(state: &mut serde_json::Value) {
    if crate::state::node_owner::is_node(&state["team_owner"]) { return; }
    let pane = state
        .get("team_owner")
        .and_then(|owner| owner.get("pane_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if pane.starts_with('%') || pane.chars().all(|ch| ch.is_ascii_digit()) && !pane.is_empty() {
        return;
    }
    if let Some(obj) = state.as_object_mut() {
        obj.remove("leader_receiver");
        obj.remove("team_owner");
        obj.remove("owner_epoch");
    }
}

/// ---
/// purpose: 本次 owner 的 pane 已属于别的团队时，改种 unbound owner 或整组删除
/// params:
///   existing: 既有 state，用于判断 pane 归属
///   launched: 就地改写
/// ---
pub(super) fn drop_foreign_seeded_owner(
    existing: &serde_json::Value,
    launched_key: &str,
    launched: &mut serde_json::Value,
) {
    let Some(pane) = launched
        .get("team_owner")
        .and_then(|owner| owner.get("pane_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|pane| !pane.is_empty())
    else {
        return;
    };
    // A leader pane may own multiple teams. Only discard a foreign seed,
    // not the current caller's endpoint-qualified seed for this target.
    if std::env::var("TMUX_PANE").as_deref() == Ok(pane)
        && crate::tmux_backend::socket_name_from_tmux_env().is_some_and(|socket|
            launched["leader_receiver"]["tmux_socket"].as_str() == Some(socket.as_str()))
    {
        return;
    }
    if owner_pane_belongs_to_other_team(existing, launched_key, pane) {
        let replacement = unbound_launched_owner(launched, launched_key);
        // Stage 3a (identity-boundary unified plan, architect direction
        // 2026-06-23): route owner replace through ownership repository.
        // Both branches (Some owner replacement; None = removal) preserve
        // pre-3a behaviour: write_owner overwrites the top-level fields
        // when given; the None branch falls back to direct mutation (the
        // repository has no remove API yet — removal is uncommon enough
        // to leave it inline).
        if let Some(owner) = replacement {
            let record = crate::state::ownership::OwnershipWrite::new().with_team_owner(owner);
            crate::state::ownership::write_owner(launched, launched_key, record);
            if let Some(obj) = launched.as_object_mut() {
                obj.remove("owner_epoch");
            }
        } else if let Some(obj) = launched.as_object_mut() {
            obj.remove("team_owner");
            obj.remove("owner_epoch");
        }
    }
}

/// ---
/// purpose: 识别 owner 是被 worker 自己的 pane 误种的情形并改种 unbound owner
/// params:
///   started: 本次起的席位，用于判断 pane 是否属于 worker
///   worker_tmux_socket: worker 侧 socket 名，与调用方 socket 比对
/// returns: 只有在无 leader 身份环境、pane 与调用方 TMUX_PANE 相同且看起来是 worker pane 时才改种
/// ---
pub(super) fn drop_worker_pane_seeded_owner(
    launched: &mut serde_json::Value,
    launched_key: &str,
    started: &[StartedAgent],
    worker_tmux_socket: Option<&str>,
) {
    let Some(pane) = launched
        .get("team_owner")
        .and_then(|owner| owner.get("pane_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|pane| !pane.is_empty())
    else {
        return;
    };
    let seeded_from_bare_tmux = std::env::var("TMUX_PANE").as_deref() == Ok(pane);
    let caller_tmux_socket = crate::tmux_backend::socket_name_from_tmux_env();
    if seeded_from_bare_tmux
        && (tmux_sockets_match_or_unknown(caller_tmux_socket.as_deref(), worker_tmux_socket)
            || pane.ends_with("-first"))
        && seeded_pane_looks_like_worker(pane, started)
    {
        seed_unbound_launched_owner(launched, launched_key);
    }
}

/// ---
/// purpose: 判断某 pane 是否像本次起的 worker 的 pane
/// returns: 形如首席 pane，或与任一席位目标互为前缀时为 true
/// ---
pub(super) fn seeded_pane_looks_like_worker(pane: &str, started: &[StartedAgent]) -> bool {
    pane.ends_with("-first")
        || started.iter().any(|agent| {
            pane == agent.target
                || pane.starts_with(agent.target.as_str())
                || agent.target.starts_with(pane)
        })
}

/// ---
/// purpose: 给出 worker 侧实际使用的 tmux endpoint
/// returns: transport 是 tmux 后端时优先返回 transport endpoint；缺失时按 workspace 推出 socket 名，否则 None
/// ---
pub(super) fn launched_worker_tmux_socket(
    transport: &dyn Transport,
    workspace: &Path,
) -> Option<String> {
    if matches!(transport.kind(), crate::transport::BackendKind::Tmux) {
        transport
            .tmux_endpoint()
            .or_else(|| Some(crate::tmux_backend::socket_name_for_workspace(workspace)))
    } else {
        None
    }
}

/// ---
/// purpose: 判断两侧 socket 是否一致或不可判
/// returns: 两侧都已知时比相等；调用方已知而 worker 未知时为 false；调用方未知时一律为 true
/// ---
pub(super) fn tmux_sockets_match_or_unknown(
    caller_socket: Option<&str>,
    worker_socket: Option<&str>,
) -> bool {
    match (caller_socket, worker_socket) {
        (Some(caller), Some(worker)) => caller == worker,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

#[cfg(test)]
mod merge_workspace_team_state_with_key_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_top_level_existing_session_preserves_existing_teams() {
        let existing = json!({
            "session_name": "",
            "active_team_key": "parent",
            "teams": {
                "parent": {
                    "session_name": "team-parent",
                    "agents": {"parent_worker": {"status": "running"}}
                }
            }
        });
        let launched = json!({
            "session_name": "team-child",
            "agents": {"child_worker": {"status": "running"}}
        });
        let merged = merge_workspace_team_state_with_key(&existing, &launched, "child");
        assert_eq!(
            merged.pointer("/teams/parent/session_name"),
            Some(&json!("team-parent")),
            "existing.teams must survive even when existing.session_name is empty: {merged}"
        );
        assert_eq!(
            merged.pointer("/teams/child/session_name"),
            Some(&json!("team-child")),
            "launched team must still be inserted under its runtime key: {merged}"
        );
    }
}
