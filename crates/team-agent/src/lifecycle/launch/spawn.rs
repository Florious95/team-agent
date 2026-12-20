//! ---
//! purpose: 冷启路径的 worker spawn 执行器，按 spec 逐个起席并汇总启动结果
//! contract:
//!   provides:
//!     - name: spawn_agents
//!       what: 按 spec 顺序起各席位，返回已起席位清单
//!     - name: agent_id_spec_source_path
//!       what: 尽力还原某席位角色文档的路径，用于审计事件
//!   depends:
//!     - crate::transport::Transport
//!     - crate::provider
//!     - crate::state::persist
//!     - crate::lifecycle::profile_launch
//!     - crate::lifecycle::worker_command_context
//! boundary:
//!   - 只负责起席与收集结果，state 落盘由 state_projection 负责
//!   - 启动提示按掉与 fast 模式启用都是尽力而为，失败不阻断
//! maturity: wired
//! ---

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::lifecycle::profile_launch::parse_provider;
use crate::lifecycle::*;
use crate::model::enums::{AuthMode, PaneLiveness, Provider, ProviderEffort};
use crate::model::ids::AgentId;
use crate::model::yaml::{self, Value};
use crate::state::persist::load_runtime_state;
use crate::transport::{PaneId, SessionName, Target, Transport, WindowName};

use crate::lifecycle::lock::{acquire_seat_lifecycle_lock, LifecycleLockRequest};

use super::*;

pub(super) struct StagedWorker {
    pub channel: String,
    #[cfg(unix)]
    pub rpc: Option<std::sync::Arc<crate::pi_rpc::Prepared>>,
    pub provider: Provider,
    pub raw_provider: String,
    pub worker_start: Instant,
    pub opens_session: bool,
    pub command_plan_ms: u64,
    pub transport_spawn_ms: u64,
    pub pane_verify_ms: u64,
}

/// ---
/// purpose: 按 spec 顺序起各席位
/// params:
///   spec_path: spec 路径，team 目录优先取 state 里的 team_dir
///   session_name: 目标 tmux session
/// returns: legacy 启动收据与独立 contract 已提交席位 ID；不为私有 socket 伪造 legacy pane
/// errors: 命令拼装或 transport spawn 失败时返回 LifecycleError
/// ---
pub(super) fn spawn_agents(
    workspace: &Path,
    spec_path: &Path,
    spec: &Value,
    session_name: &SessionName,
    transport: &dyn Transport,
    receipts: &mut super::attempt::SpawnReceipts,
    waiting: &mut Vec<StagedWorker>,
) -> Result<(Vec<StartedAgent>, Vec<AgentId>), LifecycleError> {
    // E5 解耦:team_dir(角色定义 + profiles 所在)≠ spec_path.parent()(spec 已迁出到 .team/runtime)。
    // 优先取 state.team_dir(角色目录),回落 spec_path.parent()(legacy 同目录布局)。
    let team = runtime_team_key_for_spec(spec_path, spec, session_name);
    let team_dir_buf = runtime_team_dir(workspace, &team);
    let team_dir = team_dir_buf
        .as_deref()
        .unwrap_or_else(|| spec_path.parent().unwrap_or_else(|| Path::new(".")));
    let mut started = Vec::new();
    #[cfg(unix)]
    let mut contract_started = Vec::new();
    #[cfg(not(unix))]
    let contract_started = Vec::new();
    let agents = spec_agent_values(spec);
    #[cfg(unix)]
    let has_contract = agents.iter().any(|agent| agent.get("provider").and_then(Value::as_str)
        .is_some_and(|provider| crate::contract_runtime::registry::descriptor(provider).is_some()));
    #[cfg(not(unix))]
    let has_contract = false;
    for agent in agents {
        let Some(agent_id_raw) = agent.get("id").and_then(Value::as_str) else {
            continue;
        };
        #[cfg(unix)]
        if agent
            .get("provider")
            .and_then(Value::as_str)
            .is_some_and(|provider| {
                crate::contract_runtime::registry::descriptor(provider).is_some()
            })
        {
            let team = runtime_team_key_for_spec(spec_path, spec, session_name);
            crate::contract_runtime::framework::start_role(
                workspace,
                team_dir,
                &team,
                agent_id_raw,
            )?;
            receipts.native.push(agent_id_raw.to_owned());
            contract_started.push(AgentId::new(agent_id_raw));
            // No legacy target is manufactured for the private native socket.
            // persist_spawn_agent_state projects the actual K3 seat separately.
            continue;
        }
        // A pre-upgrade Codex or Grok worker spec has no legacy runtime left;
        // refuse before any MCP file, profile or pane side effect.
        if let Some(retired) = agent
            .get("provider")
            .and_then(Value::as_str)
            .filter(|provider| crate::provider::wire::is_retired_provider(provider))
        {
            return Err(LifecycleError::Provider(
                crate::provider::wire::retired_provider_error(retired).into(),
            ));
        }
        let worker_start = Instant::now();
        let agent_id = AgentId::new(agent_id_raw);
        // No provider silently falls back to a legacy engine.
        let raw_provider = agent.get("provider").and_then(Value::as_str).unwrap_or("");
        let provider = parse_provider(raw_provider).ok_or_else(|| {
            LifecycleError::Provider(format!("unknown worker provider {raw_provider:?}"))
        })?;
        let cli_args = crate::pi_args::from_yaml(agent).map_err(LifecycleError::Provider)?;
        let auth_mode = agent
            .get("auth_mode")
            .and_then(Value::as_str)
            .and_then(parse_auth_mode)
            .unwrap_or(AuthMode::Subscription);
        let model = agent.get("model").and_then(Value::as_str);
        let adapter = crate::provider::get_adapter(provider);
        // Contract C / F6.4: pass the COMPILED agent context (resolved role/system prompt,
        // tools list, per-worker MCP config) into command construction so a real worker
        // has both the role instruction AND the callable Team Agent MCP capability.
        // probe5 RED proved that `build_command(.., None, None, ..)` left the worker
        // without `report_result`; placeholders are substituted at spawn time.
        let command_agent =
            crate::lifecycle::worker_command_context::WorkerCommandAgent::from_yaml(
                agent,
                Some(agent_id_raw),
                provider,
            )?;
        let system_prompt =
            crate::lifecycle::worker_command_context::compile_worker_system_prompt(&command_agent)?;
        effective_runtime_config_for_worker_spawn(agent, provider)?;
        let mcp_team_id = runtime_team_key_for_spec(spec_path, spec, session_name);
        let mcp_config = adapter
            .mcp_config(auth_mode)
            .map_err(|e| LifecycleError::Provider(e.to_string()))?;
        let mcp_config = resolve_mcp_config(mcp_config, workspace, agent_id_raw, &mcp_team_id);
        let mcp_config_path = if provider == Provider::Pi {
            None
        } else {
            Some(write_worker_mcp_config_for_provider(
                workspace,
                &mcp_team_id,
                agent_id_raw,
                &mcp_config,
                Some(provider),
            )?)
        };
        let profile_dir = team_dir.join("profiles");
        let profile_launch =
            crate::lifecycle::profile_launch::prepare_provider_profile_launch_with_profile_dir(
                workspace,
                agent_id_raw,
                agent,
                Some(&profile_dir),
                Some(&mcp_config),
            )?;
        let command_model = profile_launch.command_overrides.model.as_deref().or(model);
        // 0.4.x provider effort MVP step 4 + 7: resolve effort and emit
        // unsupported warning event when the spec asked for an effort the
        // provider can't satisfy.
        let agent_effort = provider_effort_for_spawn(agent, provider)?;
        if let Some(event_value) = provider_effort_event_if_dropped(agent, provider, agent_id_raw) {
            let _ = crate::event_log::EventLog::new(workspace)
                .write("provider.effort_unsupported", event_value);
        }
        let command_context = crate::provider::ProviderCommandContext {
            auth_mode,
            mcp_config: Some(&mcp_config),
            system_prompt: Some(system_prompt.as_str()),
            model: command_model,
            dangerously_skip_permissions: matches!(
                agent.get("dangerously_skip_permissions"),
                Some(Value::Bool(true))
            ),
            profile_launch: Some(&profile_launch),
            // Layer 1 self-healing (architect probe 2026-06-22): expose
            // agent_id as a display-name hint so Claude / Copilot
            // adapters can pass `--name <agent_id>`. Codex has no
            // equivalent flag and ignores the hint.
            agent_id_hint: Some(agent_id_raw),
            effort: agent_effort,
        };
        let mut plan = if provider == Provider::Pi {
            crate::lifecycle::launch::pi_mcp::materialize_pi_plan_with_args(
                crate::lifecycle::launch::pi_mcp::PiMaterializeRequest {
                    workspace,
                    team_id: &mcp_team_id,
                    agent_id: agent_id_raw,
                    model: command_model,
                    effort: agent_effort,
                    system_prompt: &system_prompt,
                    team_mcp_tools: &["send_message", "report_result", "get_team_status"],
                    mcp_config: &mcp_config,
                    session_scope: crate::lifecycle::launch::pi_mcp::PiSessionScope::Isolated,
                    session_dir: None,
                },
                &cli_args,
            )
            .map_err(|e| LifecycleError::Provider(e.to_string()))?
        } else {
            adapter
                .build_command_plan(command_context)
                .map_err(|e| LifecycleError::Provider(e.to_string()))?
        };
        if !plan.managed_mcp_config && !profile_launch.managed_mcp_config {
            if let Some(mcp_config_path) = mcp_config_path.as_ref() {
                point_native_mcp_config_at_file(&mut plan.argv, provider, mcp_config_path);
            }
        }
        // C-A-4 cr verdict v2 — Copilot BYOK(compatible_api)硬性校验:
        // "A model is required for BYOK"(help-providers 原文)。检查 agent
        // 的 model 来源:角色 spec.model > profile COPILOT_MODEL(经 env_overlay)
        // > --model 旗(本 worker 路径不在 argv 后追加用户 --model)。三者全空 → 报错
        // 含 "model" 字面,失败信息透传给 leader。
        if matches!(provider, Provider::Copilot) && auth_mode == AuthMode::CompatibleApi {
            let has_model = model.is_some_and(|s| !s.is_empty())
                || profile_launch
                    .command_overrides
                    .model
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
                || profile_launch
                    .env_overlay
                    .get("COPILOT_MODEL")
                    .is_some_and(|v| !v.is_empty());
            if !has_model {
                return Err(LifecycleError::RequirementUnmet(
                    "copilot BYOK profile requires a model (set COPILOT_MODEL, agent.model, or --model)"
                        .to_string(),
                ));
            }
        }
        // §B1 + C-7-1 + C-6-2 + C-3-2 cr verdict v2 — Copilot launch-time argv 注入:
        //   -n <agent_id>      会话命名(main-help:104)→ resume-by-name + 人查 双键
        //   -C <workspace>     双保险 cwd(main-help:55-56),防 shell 包装意外
        //   --log-dir <path>   per-worker 定向日志(help-logging)→ 故障期可读 + N18 隔离
        //   --log-level info   配套日志级别
        //   --disable-mcp-server <n>...  C-3-2 残留 MCP server 按名禁(扫 mcp list)
        if matches!(provider, Provider::Copilot) {
            plan.argv.push("-n".to_string());
            plan.argv.push(agent_id_raw.to_string());
            plan.argv.push("-C".to_string());
            plan.argv.push(workspace.to_string_lossy().to_string());
            let log_dir = workspace
                .join(".team")
                .join("logs")
                .join("copilot")
                .join(agent_id_raw);
            std::fs::create_dir_all(&log_dir)
                .map_err(|e| LifecycleError::StatePersist(format!("{}: {e}", log_dir.display())))?;
            plan.argv.push("--log-dir".to_string());
            plan.argv.push(log_dir.to_string_lossy().to_string());
            plan.argv.push("--log-level".to_string());
            plan.argv.push("info".to_string());
            // C-3-2/C-3-3 cr verdict v2 — spawn 前扫 `copilot mcp list` 找用户全局/
            // workspace 的 MCP 残留,对每个非 team_orchestrator server 追加
            // --disable-mcp-server <name>,并落 mcp-residual.txt + event。
            apply_copilot_mcp_residual_disables(
                workspace,
                agent_id_raw,
                &mut plan.argv,
                &log_dir,
            )?;
        }
        let managed_end = plan.argv.len() - cli_args.len();
        fill_spawn_placeholders_full(
            &mut plan.argv[..managed_end],
            workspace,
            agent_id_raw,
            Some(&mcp_team_id),
        );
        let mut env = crate::layout::worker_env::worker_spawn_env(
            std::env::vars(),
            workspace,
            agent_id_raw,
            Some(&mcp_team_id),
            Some(auth_mode_env_value(auth_mode)),
        );
        apply_profile_launch_env(&mut env, &profile_launch);

        // Python providers.py:145 + launch/core.py:253 — fresh launch runs the worker
        // with cwd=workspace, same as the RS fork/add and restart paths.
        let env_unset = crate::layout::worker_env::isolate_worker_spawn_env(
            provider,
            &mut env,
            extend_worker_env_unset_for_effort(
                profile_launch.env_unset.iter().cloned().collect(),
                provider,
                agent_effort.is_some(),
            ),
        );

        // BUG / C-1-2 / C-6-1 cr verdict — Copilot system_prompt 走 spawn env overlay +
        // per-worker AGENTS.md(B2 灵魂件降级):写
        //   <workspace>/.team/runtime/copilot-instructions/<agent_id>/AGENTS.md
        // 全文 == compile_worker_system_prompt 输出,并通过 spawn env
        // `COPILOT_CUSTOM_INSTRUCTIONS_DIRS=<该目录>` 让 copilot CLI 加载。
        // **禁** silent 写 ~/.copilot/AGENTS.md(C-1-2)+ **禁** -i 作首条消息(C-1-5)。
        if matches!(provider, Provider::Copilot) {
            apply_copilot_instructions_overlay(
                workspace,
                agent_id_raw,
                system_prompt.as_str(),
                &mut env,
            )?;
            // C-A-6 cr verdict v2 — Copilot worker env 全量继承下,用户 shell 的
            // COPILOT_GITHUB_TOKEN / GH_TOKEN / GITHUB_TOKEN 会穿透 + 按 cmd-login 实证
            // **优先于凭据库**(可能静默改变 auth 通道)。一期只观测不剥除(剥除是
            // 行为变更,cr 裁);命中任一就发 warn event 让 user 可见。
            let mut passthrough: Vec<String> = Vec::new();
            for key in ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
                if env.get(key).is_some_and(|v| !v.is_empty()) {
                    passthrough.push(key.to_string());
                }
            }
            if !passthrough.is_empty() {
                let event_log = crate::event_log::EventLog::new(workspace);
                let _ = event_log.write(
                    "provider.copilot.token_passthrough_warning",
                    serde_json::json!({
                        "agent_id": agent_id_raw,
                        "tokens": passthrough,
                        "reason": "user shell GITHUB_TOKEN family takes precedence over copilot credential store (cmd-login)",
                    }),
                );
            }
        }
        if cli_args.is_empty() {
            crate::provider::argv_route::apply(provider, &mut plan.argv)
                .map_err(|error| LifecycleError::Provider(error.to_string()))?;
        }
        #[cfg(unix)]
        let rpc = rpc_worker::stage(workspace, &team, agent_id_raw, &cli_args, &mut plan.argv)?;
        #[cfg(not(unix))]
        if crate::pi_args::validate(&cli_args).map_err(LifecycleError::Provider)? {
            return Err(LifecycleError::Provider("Pi RPC requires Unix".into()));
        }
        let command_plan_ms = worker_start.elapsed().as_millis() as u64;
        let spawn_epoch = u64::try_from(started.len()).unwrap_or(u64::MAX);
        let spawned_at = spawn_timestamp_for_agent(u32::try_from(spawn_epoch).unwrap_or(u32::MAX));
        // E6 层1 实证3 + 诊断留痕:落最终 worker argv(spawn 前的真实形态)。
        // 任何"--session-id 预定 UUID 没生效"必须能从 events.jsonl 回答:argv 里到底有没有它。
        // 抽出 --session-id 值单列,方便和盘上 ~/.claude/projects/<cwd> 实际落的 UUID 对账。
        {
            let session_id_in_argv = plan
                .argv
                .iter()
                .position(|a| a == "--session-id")
                .and_then(|i| plan.argv.get(i + 1))
                .cloned();
            let event_log = crate::event_log::EventLog::new(workspace);
            let _ = event_log.write(
                crate::event_log::PROVIDER_WORKER_SPAWN_ARGV,
                crate::event_log::provider_worker_spawn_argv_fields(serde_json::json!({
                    "agent_id": agent_id_raw,
                    "provider": provider,
                    "argv": plan.argv,
                    "session_id_in_argv": session_id_in_argv,
                    "expected_session_id": plan.expected_session_id.as_ref().map(|s| s.as_str()),
                    "spawn_cwd": workspace.to_string_lossy(),
                    "spawned_at": spawned_at.as_str(),
                    "source": "launch",
                    "spawn_epoch": spawn_epoch,
                })),
            );
            // 0.5.66 bypass 单源 §2.7:最终 argv 含 bypass flag → 审计留痕。
            if matches!(
                agent.get("dangerously_skip_permissions"),
                Some(Value::Bool(true))
            ) {
                let _ = event_log.write(
                    "worker.spawn_dangerously_skip_permissions",
                    serde_json::json!({
                        "agent_id": agent_id_raw,
                        "role": agent
                            .get("role")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        "provider": provider,
                        "trigger": "launch",
                        "spec_source_path": agent_id_spec_source_path(workspace, &mcp_team_id, agent_id_raw),
                    }),
                );
            }
        }
        // One independent tmux window per worker; no GUI/display layout.
        let window = WindowName::new(agent_id_raw);
        let opens_session = started.is_empty() && contract_started.is_empty();
        let channel = plan
            .pi_editor_generation
            .clone()
            .unwrap_or_else(crate::provider::adapter::next_session_token);
        let argv = transport.stage_worker(&plan.argv, Some(&channel));
        let transport_start = Instant::now();
        let spawn = if opens_session {
            transport.spawn_first_with_env_unset(
                session_name,
                &window,
                &argv,
                workspace,
                &env,
                &env_unset,
            )
        } else {
            transport.spawn_into_with_env_unset(
                session_name,
                &window,
                &argv,
                workspace,
                &env,
                &env_unset,
            )
        }
        .map_err(|e| LifecycleError::Transport(e.to_string()))?;
        let transport_spawn_ms = transport_start.elapsed().as_millis() as u64;
        receipts.opened_session |= started.is_empty() && contract_started.is_empty();
        receipts.panes.push(spawn.pane_id.clone());
        let verify_start = Instant::now();
        if matches!(transport.liveness(&spawn.pane_id), Ok(PaneLiveness::Dead)) {
            continue;
        }
        let pane_verify_ms = verify_start.elapsed().as_millis() as u64;
        #[cfg(unix)]
        if let Some(rpc) = &rpc {
            receipts
                .rpc
                .insert(agent_id_raw.to_owned(), serde_json::json!(rpc.marker));
        }
        waiting.push(StagedWorker {
            channel,
            #[cfg(unix)]
            rpc,
            provider,
            raw_provider: raw_provider.to_owned(),
            worker_start,
            opens_session,
            command_plan_ms,
            transport_spawn_ms,
            pane_verify_ms,
        });
        started.push(StartedAgent {
            agent_id,
            start_mode: StartMode::Fresh,
            target: spawn.pane_id.as_str().to_string(),
            spawned_at,
            session_id: None,
            rollout_path: None,
            pending_session_id: plan.expected_session_id.clone(),
            claude_config_dir: profile_launch.claude_config_dir.clone(),
            provider_projects_root: plan
                .provider_projects_root
                .clone()
                .or_else(|| profile_launch.claude_projects_root.clone()),
            managed_mcp_config: plan.managed_mcp_config || profile_launch.managed_mcp_config,
            pi_editor_generation: plan.pi_editor_generation,
        });
        if has_contract && contract_started.is_empty() && started.len() == 1 {
            // A native seat following the first legacy seat must be able to
            // verify the same session before borrowing it, not after the batch.
            let selected = crate::state::selector::resolve_active_team_readonly(workspace,
                Some(&mcp_team_id), crate::state::selector::SelectorMode::RuntimeOnly)
                .map_err(|e| LifecycleError::TeamSelect(e.to_string()))?;
            let generation = crate::state::projection::session_generation(&selected.state)
                .unwrap_or(session_name.as_str());
            transport.set_session_owner_with_generation(session_name, workspace, &mcp_team_id, generation)
                .map_err(|e| LifecycleError::Transport(e.to_string()))?;
        }
    }
    Ok((started, contract_started))
}

fn runtime_team_dir(workspace: &Path, team: &str) -> Option<PathBuf> {
    let state = crate::state::projection::select_runtime_state(workspace, Some(team)).ok()?;
    state.get("team_dir")?.as_str().filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// ---
/// purpose: 尽力还原某席位角色文档的路径
/// returns: state 里有 team_dir 时用它下的 agents 目录，否则退到 workspace 下的当前团队目录
/// ---
/// 0.5.66 bypass 单源 §2.7:审计事件里角色 md 的 spec 来源路径(尽力解析,失败空串)。
pub(crate) fn agent_id_spec_source_path(workspace: &Path, team: &str, agent_id: &str) -> String {
    runtime_team_dir(workspace, team)
        .map(|dir| dir.join("agents").join(format!("{agent_id}.md")))
        .unwrap_or_else(|| {
            workspace
                .join(".team/start-source").join(team).join("agents")
                .join(format!("{agent_id}.md"))
        })
        .display()
        .to_string()
}
